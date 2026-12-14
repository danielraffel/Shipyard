//! Honour `defect-fix` queue removals: a head removed for a defect is not
//! put back.
//!
//! The ghapp queue-removal guard appends every removal it allows to
//! `$GHAPP_QUEUE_REMOVAL_LOG` when set, else
//! `$XDG_STATE_HOME/shipyard/queue-removals.jsonl` (default
//! `~/.local/state/shipyard/queue-removals.jsonl`): one JSON line with `at`,
//! `reason`, `note`, `host`, `session` and `targets` (`repo`, `pr`, `head`).
//! On 2026-11-13 the coordinator removed Generous-Corp/vellum#406 at head
//! `ef8a1db2` with reason `defect-fix` at 17:05:03Z; 40 seconds later the
//! steward enqueued the same head again. It was doomed the same way, and the
//! queue lock kept the ready fix from being pushed.
//!
//! **Every host's ledger.** The guard writes on the host that dequeued, and
//! the steward commonly runs elsewhere, so each pass reads the local file and
//! the ledger of every `ssh` host in the machine host table
//! ([`read_fleet`]; the remote read is `shipyard who`'s, which prints a
//! marker line per ledger and an end marker, so an answer without them is an
//! error, never "no removals"). Hosts are read in parallel, each bounded to
//! 20 s. Each row's `host` is set to the source that served it (`local` or
//! the ssh target), never trusted from the line.
//!
//! A `defect-fix` removal of head X of a pull request refuses every steward
//! admission of X (enqueue, exact-head merge, and the native-arm backstop)
//! until the head changes, reported as `blocked_on`
//! `defect_fix_removed:<reason>` with the repair lane as the next actor. A
//! new head is admitted as usual. Rows never expire: a row only ever blocks
//! its exact head, so pushing a new head clears it. A row recorded in error
//! is cleared by deleting its line from the ledger on the host the refusal
//! names (`from <host>`); the next pass that reads that host drops it. The
//! steward's own `dequeue_doomed_groups` act appends its removal to the
//! local ledger ([`append`]), so it is honoured the same way.
//!
//! **An unreadable source.** A missing local file is no record only when
//! there are no cached local removals. A dangling symlink is unreadable. A source
//! that
//! cannot be read (an unreachable host, an unreadable file, an answer
//! without its markers, an unreadable host table) is logged in the pass
//! report and never stalls the whole queue. The pass honours every row it
//! read this time plus the cached rows of each source it could not read (the
//! steward ledger keeps rows per source, so one dead host freezes only its
//! own rows), keeps `error` set, and does not advance the last good read.
//! For as long as the error lasts it also holds heads it cannot judge
//! ([`unjudgeable`]; one queue-state read per admission): a head removed
//! from the queue, other than by a merge, after the oldest last good read of
//! an unread source, or, when that source was never read, a head with any
//! such removal. Malformed lines are skipped and counted, never an error.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::who::{
    DEFECT_FIX_CONFIRMED, RemovalResolutions, exact_removal_correlation, removal_receipt_key,
};

/// The removal reason this module honours.
pub(super) const DEFECT_FIX: &str = "defect-fix";
pub(super) const PENDING: &str = "defect_fix_removal_pending";
/// Retracts the latest `defect-fix` line of a head: the steward wrote it
/// ahead of a dequeue that then failed while the entry stayed queued.
pub(super) const DEFECT_FIX_VOID: &str = "defect-fix-void";
/// The source tag for this host's own ledger file.
pub(super) const LOCAL: &str = "local";
/// The variable the queue-removal guard writes its ledger to, when set.
pub(super) const LOG_ENV: &str = "GHAPP_QUEUE_REMOVAL_LOG";

/// Reads one remote host's removals ledger by its ssh target.
pub(super) type HostReader<'a> = &'a (dyn Fn(&str) -> Result<String, String> + Sync);

/// One `defect-fix` removal of one head.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub(super) struct Removal {
    pub(super) repo: String,
    pub(super) pr: u64,
    /// Lowercase head.
    pub(super) head: String,
    pub(super) reason: String,
    pub(super) at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) note: Option<String>,
    /// The source that served the row: `local` or the ssh target.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) intent: Option<String>,
    /// A `defect-fix-void` line: it cancels only its correlated intent.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(super) void: bool,
}

/// What the steward ledger keeps between passes.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
pub(super) struct Cache {
    /// RFC 3339 of the last pass that read every source.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) last_good_at: Option<String>,
    /// Every `defect-fix` removal read, each tagged with its source in
    /// `host`: the last good rows of every source.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) removals: Vec<Removal>,
    /// RFC 3339 of each source's last good read.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(super) host_last_good_at: BTreeMap<String, String>,
}

/// This pass's reading.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub(super) struct Reading {
    pub(super) removals: Vec<Removal>,
    /// Malformed lines skipped.
    pub(super) skipped: usize,
    /// Why a source could not be read, when one could not.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) error: Option<String>,
    /// The oldest last good read of a source that could not be read; `None`
    /// with `error` set when one was never read.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) last_good_at: Option<DateTime<Utc>>,
}

/// The ledger the ghapp queue-removal guard writes on this host.
#[must_use]
pub(super) fn ledger_path() -> PathBuf {
    ledger_path_from(|key| std::env::var_os(key))
}

/// [`ledger_path`] over an environment lookup, resolved as
/// `scripts/ghapp_queue_removal_guard.py`'s `removal_log_path` does: a
/// non-empty `$GHAPP_QUEUE_REMOVAL_LOG`, else a non-empty `$XDG_STATE_HOME`
/// or `~/.local/state`, then `shipyard/queue-removals.jsonl`.
#[must_use]
pub(super) fn ledger_path_from(env: impl Fn(&str) -> Option<OsString>) -> PathBuf {
    if let Some(log) = env(LOG_ENV).filter(|value| !value.is_empty()) {
        return PathBuf::from(log);
    }
    let state = env("XDG_STATE_HOME")
        .filter(|value| !value.is_empty())
        .map_or_else(
            || {
                env("HOME")
                    .map(PathBuf::from)
                    .unwrap_or_default()
                    .join(".local")
                    .join("state")
            },
            PathBuf::from,
        );
    state.join("shipyard").join("queue-removals.jsonl")
}

/// Parse the ledger text: every `defect-fix` target, and how many lines
/// were skipped.
#[must_use]
pub(super) fn parse(text: &str) -> (Vec<Removal>, usize) {
    let mut out = Vec::new();
    let mut skipped = 0;
    for line in text.lines().filter(|line| !line.trim().is_empty()) {
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            skipped += 1;
            continue;
        };
        let text = |value: &Value, key: &str| {
            value
                .get(key)
                .and_then(Value::as_str)
                .map(str::to_owned)
                .filter(|text| !text.is_empty())
        };
        let (Some(reason), Some(at)) = (text(&value, "reason"), text(&value, "at")) else {
            skipped += 1;
            continue;
        };
        if !matches!(
            reason.as_str(),
            DEFECT_FIX | DEFECT_FIX_VOID | DEFECT_FIX_CONFIRMED
        ) {
            continue;
        }
        let void = reason == DEFECT_FIX_VOID;
        let intent =
            text(&value, "intent").filter(|intent| !intent.chars().any(char::is_whitespace));
        let correlated_event = reason != DEFECT_FIX;
        if correlated_event && (intent.is_none() || DateTime::parse_from_rfc3339(&at).is_err()) {
            skipped += 1;
            continue;
        }
        for target in value
            .get("targets")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let (Some(repo), Some(pr), Some(head)) = (
                text(target, "repo"),
                target.get("pr").and_then(Value::as_u64),
                text(target, "head"),
            ) else {
                skipped += 1;
                continue;
            };
            if correlated_event && (pr == 0 || !crate::object_id::is_full_object_id(&head))
                || reason == DEFECT_FIX_CONFIRMED
                    && intent
                        .as_deref()
                        .and_then(|id| removal_receipt_key(id, &repo, pr))
                        .is_none()
            {
                skipped += 1;
                continue;
            }
            out.push(Removal {
                repo,
                pr,
                head: head.to_ascii_lowercase(),
                reason: reason.clone(),
                at: at.clone(),
                note: text(&value, "note"),
                host: text(&value, "host"),
                intent: intent.clone(),
                void,
            });
        }
    }
    (out, skipped)
}

/// Read the removal ledger from this host and every `ssh` host in the
/// machine host table under `global_dir`, and update the steward's cache.
pub(super) fn read_fleet(
    global_dir: Option<&Path>,
    local_path: &Path,
    cache: &mut Cache,
    now: DateTime<Utc>,
) -> Reading {
    read_fleet_with(
        &fleet_targets(global_dir),
        local_path,
        cache,
        now,
        &ssh_removals,
    )
}

/// This host's ledger alone, for tests that need no remote answer.
#[cfg(test)]
pub(super) fn read(path: &Path, cache: &mut Cache, now: DateTime<Utc>) -> Reading {
    read_fleet_with(&Ok(Vec::new()), path, cache, now, &|_: &str| {
        Err("no remote host expected".to_owned())
    })
}

/// The distinct `ssh` targets of the machine host table.
fn fleet_targets(global_dir: Option<&Path>) -> Result<Vec<String>, String> {
    let Some(dir) = global_dir else {
        return Ok(Vec::new());
    };
    let config = crate::config::LoadedConfig::load_machine_global_from_dir(dir.to_path_buf())
        .map_err(|error| format!("machine host config: {error}"))?;
    let targets: BTreeSet<String> = crate::capacity::parse_host_classes(&config.data)?
        .into_iter()
        .filter_map(|host| host.ssh)
        .collect();
    Ok(targets.into_iter().collect())
}

/// The removals ledger of one host, over ssh, with `shipyard who`'s reader.
fn ssh_removals(target: &str) -> Result<String, String> {
    crate::app::who_cmd::read_ledgers(
        Some(target),
        &format!("queue-removals ledger on {target}"),
        None,
    )
    .map(|ledgers| ledgers.removals)
}

fn read_local(path: &Path, cache: &Cache) -> Result<String, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(text),
        Err(error)
            if error.kind() == std::io::ErrorKind::NotFound
                && matches!(std::fs::symlink_metadata(path), Err(ref metadata_error)
                    if metadata_error.kind() == std::io::ErrorKind::NotFound)
                && !cache
                    .removals
                    .iter()
                    .any(|row| row.host.as_deref() == Some(LOCAL)) =>
        {
            Ok(String::new())
        }
        Err(error) => Err(format!("{}: {error}", path.display())),
    }
}

fn parse_time(at: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(at)
        .ok()
        .map(|at| at.with_timezone(&Utc))
}

/// [`read_fleet`] over a host list and a host reader. Every source that
/// answers replaces its cached rows; a source that cannot be read keeps its
/// cached rows, sets `error`, and keeps the last good read where it was.
pub(super) fn read_fleet_with(
    targets: &Result<Vec<String>, String>,
    local_path: &Path,
    cache: &mut Cache,
    now: DateTime<Utc>,
    reader: HostReader<'_>,
) -> Reading {
    let remote: &[String] = targets.as_deref().unwrap_or(&[]);
    let answers = std::iter::once((LOCAL.to_owned(), read_local(local_path, cache)))
        .chain(read_hosts(remote, reader));

    let mut fresh = Vec::new();
    let mut skipped = 0;
    let mut errors = Vec::new();
    let mut answered = BTreeSet::new();
    let mut unread = Vec::new();
    if let Err(error) = targets {
        errors.push(error.clone());
    }
    for (source, answer) in answers {
        match answer {
            Ok(text) => {
                let (mut found, bad) = parse(&text);
                for removal in &mut found {
                    removal.host = Some(source.clone());
                }
                fresh.extend(found);
                skipped += bad;
                answered.insert(source);
            }
            Err(error) => {
                errors.push(if source == LOCAL {
                    format!("local ledger {error}")
                } else {
                    format!("host {source}: {error}")
                });
                unread.push(source);
            }
        }
    }
    // A cache from before per-source times: its last good read covered every
    // source it knew, so it seeds the time of each source unread now.
    if cache.host_last_good_at.is_empty()
        && let Some(global) = cache.last_good_at.clone()
    {
        for source in &unread {
            cache
                .host_last_good_at
                .insert(source.clone(), global.clone());
        }
    }
    let stamp = now.to_rfc3339();
    for source in &answered {
        cache
            .host_last_good_at
            .insert(source.clone(), stamp.clone());
    }

    if errors.is_empty() {
        cache.last_good_at = Some(stamp);
        cache.removals.clone_from(&fresh);
        cache
            .host_last_good_at
            .retain(|source, _| answered.contains(source));
        return Reading {
            removals: dedup(fresh),
            skipped,
            ..Reading::default()
        };
    }

    // Keep the cached rows of every source that did not answer (rows with
    // no source tag, from an older steward, included), then this pass's.
    let mut rows: Vec<Removal> = cache
        .removals
        .iter()
        .filter(|removal| {
            removal
                .host
                .as_deref()
                .is_none_or(|host| !answered.contains(host))
        })
        .cloned()
        .collect();
    rows.extend(fresh);
    cache.removals.clone_from(&rows);

    // Heads removed after the oldest last good read of an unread source are
    // unjudgeable; a source never read has none. An unread host table falls
    // back to the last read of every source.
    let last_good_at = if targets.is_err() {
        cache.last_good_at.as_deref().and_then(parse_time)
    } else {
        oldest_last_good(cache, &unread)
    };
    Reading {
        removals: dedup(rows),
        skipped,
        error: Some(errors.join("; ")),
        last_good_at,
    }
}

/// Read every remote host in parallel, each answer paired with its target.
fn read_hosts(remote: &[String], reader: HostReader<'_>) -> Vec<(String, Result<String, String>)> {
    std::thread::scope(|scope| {
        let readers: Vec<_> = remote
            .iter()
            .map(|target| (target, scope.spawn(move || reader(target))))
            .collect();
        readers
            .into_iter()
            .map(|(target, handle)| {
                let answer = handle
                    .join()
                    .unwrap_or_else(|_| Err("the host reader panicked".to_owned()));
                (target.clone(), answer)
            })
            .collect()
    })
}

/// The oldest last good read among `unread` sources; `None` when one was
/// never read.
fn oldest_last_good(cache: &Cache, unread: &[String]) -> Option<DateTime<Utc>> {
    unread
        .iter()
        .map(|source| {
            cache
                .host_last_good_at
                .get(source)
                .and_then(|at| parse_time(at))
        })
        .try_fold(None, |oldest: Option<DateTime<Utc>>, at| {
            at.map(|at| Some(oldest.map_or(at, |oldest| oldest.min(at))))
        })
        .flatten()
}

/// One row per (repo, pull request, head, time, reason, intent): the same ledger can be read
/// twice, as `local` and over ssh, when this host is in the host table.
fn dedup(rows: Vec<Removal>) -> Vec<Removal> {
    let mut seen = BTreeSet::new();
    rows.into_iter()
        .filter(|removal| {
            seen.insert((
                removal.repo.to_ascii_lowercase(),
                removal.pr,
                removal.head.to_ascii_lowercase(),
                removal.at.clone(),
                removal.reason.clone(),
                removal.intent.clone(),
                removal.void,
            ))
        })
        .collect()
}

impl Reading {
    /// The `defect-fix` removal that blocks this exact head, if any.
    /// A void retracts only its own provisional removal. Uncorrelated
    /// removals remain in force regardless of subsequent malformed voids.
    pub(super) fn blocking(&self, repo: &str, pr: u64, head: &str) -> Option<&Removal> {
        self.blocking_with_confirmation(repo, pr, head)
            .map(|(removal, _)| removal)
    }

    fn blocking_with_confirmation(
        &self,
        repo: &str,
        pr: u64,
        head: &str,
    ) -> Option<(&Removal, bool)> {
        let mut resolutions = RemovalResolutions::default();
        for removal in self.removals.iter().rev().filter(|removal| {
            removal.repo.eq_ignore_ascii_case(repo)
                && removal.pr == pr
                && removal.head.eq_ignore_ascii_case(head)
        }) {
            let key = removal.intent.as_deref().and_then(|intent| {
                exact_removal_correlation(intent, &removal.repo, removal.pr, &removal.head)
            });
            if removal.reason == DEFECT_FIX && !removal.void {
                if key.as_ref().is_none_or(|key| !resolutions.is_voided(key)) {
                    return Some((
                        removal,
                        key.as_ref().is_some_and(|key| {
                            resolutions.is_confirmed(key)
                                && DateTime::parse_from_rfc3339(&removal.at).is_ok()
                        }),
                    ));
                }
            } else if let Some(key) = key {
                resolutions.record(&removal.reason, key);
            }
        }
        None
    }

    /// The admission refusal for this exact head, if any.
    pub(super) fn refusal(
        &self,
        repo: &str,
        pr: u64,
        head: &str,
        ledger: &super::StewardLedger,
    ) -> Option<(String, String)> {
        let (removal, confirmed) = self.blocking_with_confirmation(repo, pr, head)?;
        Some(refusal(removal, confirmed, ledger))
    }

    /// A fresh, correlated void can settle an intent without a queue read.
    pub(super) fn has_void(&self, repo: &str, pr: u64, head: &str, intent: &str) -> bool {
        self.error.is_none()
            && self
                .removals
                .iter()
                .rev()
                .find(|removal| {
                    removal.repo.eq_ignore_ascii_case(repo)
                        && removal.pr == pr
                        && removal.head.eq_ignore_ascii_case(head)
                        && removal.intent.as_deref() == Some(intent)
                })
                .is_some_and(|removal| removal.void)
    }

    /// Report lines.
    pub(super) fn lines(&self) -> Vec<String> {
        let mut lines = Vec::new();
        if let Some(error) = &self.error {
            lines.push(format!(
                "queue-removals ledger unreadable ({error}); honouring the rows read and the last good rows of each unread source, and holding heads removed from the queue {}",
                self.last_good_at.map_or_else(
                    || "at any time (a source was never read)".to_owned(),
                    |at| format!("since {}", at.to_rfc3339())
                )
            ));
        }
        if self.skipped > 0 {
            lines.push(format!(
                "queue-removals ledger: {} malformed line(s) skipped",
                self.skipped
            ));
        }
        lines
    }
}

/// The refusal for an admission of `head`: `(token, detail)`.
fn refusal(removal: &Removal, confirmed: bool, ledger: &super::StewardLedger) -> (String, String) {
    if !confirmed
        && let Some(intent) = removal.intent.as_deref()
        && !confirmed_intent(removal, ledger, intent)
    {
        return (
            PENDING.to_owned(),
            "Dequeue outcome unresolved. Admission is held for this head.".to_owned(),
        );
    }

    (
        format!("defect_fix_removed:{}", removal.reason),
        format!(
            "head {} was removed from the merge queue for a defect at {}{}{}; it is not put back until the head changes",
            removal.head.get(..12).unwrap_or(&removal.head),
            removal.at,
            removal
                .host
                .as_deref()
                .map_or_else(String::new, |host| format!(" from {host}")),
            removal
                .note
                .as_deref()
                .map_or_else(String::new, |note| format!(": {note}"))
        ),
    )
}

fn confirmed_intent(removal: &Removal, ledger: &super::StewardLedger, intent: &str) -> bool {
    let Some(key) = removal_receipt_key(intent, &removal.repo, removal.pr) else {
        return false;
    };
    ledger.doomed_dequeues.get(key).is_some_and(|receipt| {
        receipt.outcome == "dequeued"
            && receipt.intent_id.as_deref() == Some(intent)
            && receipt
                .entry_id
                .as_ref()
                .is_some_and(|id| !id.trim().is_empty())
            && receipt
                .head
                .as_ref()
                .is_some_and(|head| head.eq_ignore_ascii_case(&removal.head))
    })
}

/// Whether, while a source is unreadable, the head's queue timeline
/// (`queue`) holds a non-merge removal an unseen record could cover: one
/// after the last good read, or any one when there was none.
pub(super) fn unjudgeable(reading: &Reading, queue: &Value, head: &str) -> bool {
    if reading.error.is_none() {
        return false;
    }
    // Every non-merge removal of the head, manual ones included.
    let ejections = crate::head_approval::head_ejections(queue, head);
    let Some(last_good) = reading.last_good_at else {
        return !ejections.is_empty();
    };
    ejections
        .iter()
        .filter_map(|ejection| ejection.at.as_deref())
        .filter_map(parse_time)
        .any(|at| at > last_good)
}

/// Append the steward's own `defect-fix` removal, in the guard's format.
#[cfg(test)]
pub(super) fn append(
    path: &Path,
    repo: &str,
    pr: u64,
    head: &str,
    note: &str,
    now: DateTime<Utc>,
) -> Result<(), String> {
    append_reason(path, DEFECT_FIX, repo, pr, head, note, now, None)
}

pub(super) fn append_intent(
    path: &Path,
    repo: &str,
    pr: u64,
    head: &str,
    note: &str,
    now: DateTime<Utc>,
    intent: &str,
) -> Result<(), String> {
    append_reason(path, DEFECT_FIX, repo, pr, head, note, now, Some(intent))
}

pub(super) fn append_confirmation(
    path: &Path,
    repo: &str,
    pr: u64,
    head: &str,
    now: DateTime<Utc>,
    intent: &str,
) -> Result<(), String> {
    append_reason(
        path,
        DEFECT_FIX_CONFIRMED,
        repo,
        pr,
        head,
        "dequeue accepted",
        now,
        Some(intent),
    )
}

/// Publish confirmations left in the steward ledger by a stopped pass.
pub(super) fn reconcile_confirmations(
    path: &Path,
    repo: &str,
    ledger: &super::StewardLedger,
    reading: &Reading,
    now: DateTime<Utc>,
) -> Vec<String> {
    let mut lines = Vec::new();
    if reading.error.is_some() {
        return lines;
    }
    let mut settled = std::collections::HashSet::new();
    for removal in reading
        .removals
        .iter()
        .rev()
        .filter(|row| row.repo.eq_ignore_ascii_case(repo))
    {
        let Some(intent) = removal.intent.as_deref() else {
            continue;
        };
        let key = (removal.pr, removal.head.as_str(), intent);
        if removal.void || removal.reason == DEFECT_FIX_CONFIRMED {
            settled.insert(key);
        } else if !settled.contains(&key) && confirmed_intent(removal, ledger, intent) {
            match append_confirmation(path, repo, removal.pr, &removal.head, now, intent) {
                Ok(()) => {
                    settled.insert(key);
                }
                Err(error) => lines.push(format!(
                    "merge-group-stalled #{}: dequeue confirmation could not be published: {error}",
                    removal.pr
                )),
            }
        }
    }
    lines
}

pub(super) fn append_void_intent(
    path: &Path,
    repo: &str,
    pr: u64,
    head: &str,
    note: &str,
    now: DateTime<Utc>,
    intent: &str,
) -> Result<(), String> {
    append_reason(
        path,
        DEFECT_FIX_VOID,
        repo,
        pr,
        head,
        note,
        now,
        Some(intent),
    )
}

#[allow(clippy::too_many_arguments)] // One ledger line's path, identity, note, time and correlation.
fn append_reason(
    path: &Path,
    reason: &str,
    repo: &str,
    pr: u64,
    head: &str,
    note: &str,
    now: DateTime<Utc>,
    intent: Option<&str>,
) -> Result<(), String> {
    use crate::durable_file::{line_tail_start, sync_file, sync_parent_directory};
    use fs2::FileExt;
    use std::io::{Read as _, Seek as _, SeekFrom, Write as _};

    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    }
    let line = json!({
        "at": now.to_rfc3339(),
        "reason": reason,
        "note": note,
        "host": "shipyard-merge-steward",
        "intent": intent,
        "fix_pr": null,
        "targets": [{"repo": repo, "pr": pr, "head": head}],
    });
    let mut options = std::fs::OpenOptions::new();
    #[cfg(unix)]
    options.append(true);
    let mut file = options
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)
        .map_err(|error| error.to_string())?;
    // The manual removal guard takes the same inode lock.
    let mut append = || -> std::io::Result<()> {
        FileExt::lock_exclusive(&file)?;
        if let Some(start) = line_tail_start(&mut file)? {
            file.seek(SeekFrom::Start(start))?;
            let mut tail = Vec::new();
            file.read_to_end(&mut tail)?;
            if serde_json::from_slice::<Value>(&tail).is_ok() {
                file.write_all(b"\n")?;
            } else {
                file.set_len(start)?;
            }
        }
        file.seek(SeekFrom::End(0))?;
        file.write_all(format!("{line}\n").as_bytes())?;
        sync_file(&file)?;
        sync_parent_directory(path)
    };
    append().map_err(|error| error.to_string())
}
