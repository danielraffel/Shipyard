use super::{
    CliFailure, LedgerAudit, OpenOptions, Path, PendingMutationKind, StewardLedger, Utc, Write, fs,
};
use crate::queue::replace_file_with_windows_retry;
use serde_json::Value;

pub(super) fn attempt_key(repo: &str, pr: u64, head: &str, run_id: u64) -> String {
    format!("{repo}#{pr}:{head}:{run_id}")
}

/// Rerun budget key for one required check on one head. A rerun counts
/// against the check as well as the run, so a fresh run of the same check on
/// the same head cannot buy a second rerun.
pub(super) fn check_attempt_key(repo: &str, pr: u64, head: &str, context: &str) -> String {
    format!("{repo}#{pr}:{head}:check:{context}")
}

pub(super) fn record_audit(ledger: &mut StewardLedger, repo: &str, subject: &str, action: &str) {
    ledger.audit.push(LedgerAudit {
        at: Utc::now().to_rfc3339(),
        repo: repo.to_owned(),
        subject: subject.to_owned(),
        action: action.to_owned(),
    });
    if ledger.audit.len() > 1_000 {
        ledger.audit.drain(..ledger.audit.len() - 1_000);
    }
}

pub(super) fn persist_pending_mutation_correlation(
    ledger: &mut StewardLedger,
    ledger_path: &Path,
    key: &str,
    correlation_id: &str,
    mutation_kind: PendingMutationKind,
    action: &str,
) -> Result<(), String> {
    let pending = ledger
        .pending_cancellations
        .get_mut(key)
        .ok_or_else(|| "pending cancellation record disappeared".to_owned())?;
    correlation_id.clone_into(&mut pending.mutation_correlation_id);
    pending.mutation_kind = mutation_kind;
    let repo = pending.repo.clone();
    let run_id = pending.run_id;
    record_audit(ledger, &repo, &format!("capacity-run:{run_id}"), action);
    save_ledger(ledger_path, ledger).map_err(|error| {
        format!(
            "could not persist pending mutation correlation: {}",
            error.message
        )
    })
}

/// Ledger paths this process saves by merge (`--scoped-lock`). Every other
/// save writes the ledger as held, byte for byte as it always did.
static SCOPED_SAVES: std::sync::Mutex<std::collections::BTreeSet<std::path::PathBuf>> =
    std::sync::Mutex::new(std::collections::BTreeSet::new());

/// Keeps `path` in merge-save mode until dropped.
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "the --scoped-lock steward pass turns merging saves on; it lands next"
    )
)]
pub(super) struct ScopedSaves(std::path::PathBuf);

/// Save and load `path` by merge, for a scoped pass.
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "the --scoped-lock steward pass turns merging saves on; it lands next"
    )
)]
pub(super) fn enable_scoped_saves(path: &Path) -> ScopedSaves {
    SCOPED_SAVES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(path.to_path_buf());
    ScopedSaves(path.to_path_buf())
}

impl Drop for ScopedSaves {
    fn drop(&mut self) {
        SCOPED_SAVES
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.0);
    }
}

fn is_scoped(path: &Path) -> bool {
    SCOPED_SAVES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .contains(path)
}

pub(super) fn load_ledger(path: &Path) -> Result<StewardLedger, CliFailure> {
    if let Some(ledger) = load_existing_ledger(path)? {
        return Ok(ledger);
    }
    let ledger = StewardLedger::default();
    if is_scoped(path) {
        // No ledger yet: what this pass loaded is the empty ledger. Without a
        // baseline the save would publish the whole snapshot and erase what a
        // concurrent first pass wrote in the meantime.
        let empty = serde_json::to_value(&ledger).map_err(|error| {
            CliFailure::new(1, format!("could not encode steward ledger: {error}"))
        })?;
        *ledger
            .baseline
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(empty);
    }
    Ok(ledger)
}

pub(super) fn load_existing_ledger(path: &Path) -> Result<Option<StewardLedger>, CliFailure> {
    match fs::read_to_string(path) {
        Ok(raw) => {
            let invalid = |error: serde_json::Error| {
                CliFailure::new(1, format!("invalid steward ledger: {error}"))
            };
            // Typed directly: a Value would collapse a duplicated field.
            let ledger: StewardLedger = serde_json::from_str(&raw).map_err(invalid)?;
            if is_scoped(path) {
                // Remember what was loaded, as the ledger serializes it, so a
                // save can tell this process's changes from another's.
                let held = serde_json::to_value(&ledger).map_err(invalid)?;
                *ledger
                    .baseline
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(held);
            }
            Ok(Some(ledger))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(CliFailure::new(
            1,
            format!("could not read steward ledger {}: {error}", path.display()),
        )),
    }
}

pub(super) fn save_ledger(path: &Path, ledger: &StewardLedger) -> Result<(), CliFailure> {
    let _writer_domain = crate::writer_domain_lease::acquire_for_protected_path(path)
        .map_err(|error| CliFailure::new(1, error.to_string()))?;
    write_ledger(path, ledger, WRITE_LOCK_WAIT)
}

/// Save advisory intent without waiting for the production writer domain.
pub(super) fn try_save_ledger(path: &Path, ledger: &StewardLedger) -> Result<(), CliFailure> {
    let _writer_domain = crate::writer_domain_lease::acquire_for_protected_path_with_timeout(
        path,
        std::time::Duration::ZERO,
    )
    .map_err(|error| CliFailure::new(1, error.to_string()))?;
    write_ledger(path, ledger, std::time::Duration::ZERO)
}

/// How long a save waits for another process's save to finish. A save is a
/// read, a merge and a rename, so this is long enough for any real writer.
const WRITE_LOCK_WAIT: std::time::Duration = std::time::Duration::from_secs(30);
const AUDIT_CAP: usize = 1_000;

/// The lock that serializes saves (never a pass): held across the reload,
/// merge and rename, so two passes' writes apply one after the other.
fn acquire_write_lock(
    path: &Path,
    wait: std::time::Duration,
) -> Result<crate::file_lock::LockedFile, CliFailure> {
    use fs2::FileExt as _;
    let lock_path = path.with_extension("json.write.lock");
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&lock_path)
        .map_err(|error| {
            CliFailure::new(
                1,
                format!(
                    "could not open ledger write lock {}: {error}",
                    lock_path.display()
                ),
            )
        })?;
    let deadline = std::time::Instant::now() + wait;
    loop {
        match file.try_lock_exclusive() {
            Ok(()) => return Ok(crate::file_lock::LockedFile::new(file)),
            Err(error) if crate::merge_queue_control::lock_is_contended(&error) => {
                if std::time::Instant::now() >= deadline {
                    return Err(CliFailure::new(
                        1,
                        format!(
                            "could not lock steward ledger writes {}: another save is in progress",
                            lock_path.display()
                        ),
                    ));
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            Err(error) => {
                return Err(CliFailure::new(
                    1,
                    format!("could not lock {}: {error}", lock_path.display()),
                ));
            }
        }
    }
}

/// What a scoped save writes: the held ledger merged over the ledger on disk
/// now. Under the write lock that read is the snapshot being replaced, so an
/// unreadable or invalid one refuses the save; none on disk, or no baseline,
/// merges onto the empty ledger. A pending cancellation this process changed
/// must survive the merge exactly (correlation and kind), else it conflicts.
fn publishable(
    path: &Path,
    ledger: &StewardLedger,
    ours: &serde_json::Value,
) -> Result<serde_json::Value, CliFailure> {
    let refuse =
        |detail: String| CliFailure::new(1, format!("refusing to save the ledger: {detail}"));
    let empty = || {
        serde_json::to_value(StewardLedger::default())
            .map_err(|error| refuse(format!("could not encode the empty ledger: {error}")))
    };
    let base = ledger
        .baseline
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    let base = match base {
        Some(base) => base,
        None => empty()?,
    };
    let disk = match fs::read_to_string(path) {
        Ok(raw) => {
            // Typed, so a duplicated field is rejected, not collapsed.
            let typed: StewardLedger = serde_json::from_str(&raw)
                .map_err(|error| refuse(format!("the ledger on disk is invalid: {error}")))?;
            serde_json::to_value(&typed)
                .map_err(|error| refuse(format!("could not encode the ledger on disk: {error}")))?
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => empty()?,
        Err(error) => {
            return Err(refuse(format!(
                "could not read the ledger on disk: {error}"
            )));
        }
    };
    let mut merged = super::ledger_merge::merge(&base, ours, &disk);
    require_pending_updates(&base, ours, &merged).map_err(refuse)?;
    // Entries from both passes are in write order; put them in time order
    // (`at` is RFC 3339 from one clock format) so the cap drops the oldest.
    if let Some(audit) = merged
        .get_mut("audit")
        .and_then(serde_json::Value::as_array_mut)
    {
        audit.sort_by(|a, b| {
            let at = |entry: &serde_json::Value| {
                entry
                    .get("at")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("")
                    .to_owned()
            };
            at(a).cmp(&at(b))
        });
        if audit.len() > AUDIT_CAP {
            audit.drain(..audit.len() - AUDIT_CAP);
        }
    }
    serde_json::from_value::<StewardLedger>(merged.clone())
        .map_err(|error| refuse(format!("the merged ledger is invalid: {error}")))?;
    Ok(merged)
}

fn require_pending_updates(base: &Value, ours: &Value, merged: &Value) -> Result<(), String> {
    fn at<'a>(value: &'a Value, key: &str) -> Option<&'a Value> {
        value.get("pending_cancellations")?.get(key)
    }
    let held = ours.get("pending_cancellations").and_then(Value::as_object);
    for (key, record) in held.into_iter().flatten() {
        let kept = |field: &str| at(merged, key).and_then(|c| c.get(field)) == record.get(field);
        if at(base, key) != Some(record)
            && !(kept("mutation_correlation_id") && kept("mutation_kind"))
        {
            return Err(format!(
                "pending cancellation {key} was removed or replaced by another pass; its update was not saved"
            ));
        }
    }
    Ok(())
}

fn write_ledger(
    path: &Path,
    ledger: &StewardLedger,
    lock_wait: std::time::Duration,
) -> Result<(), CliFailure> {
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        fs::create_dir_all(parent).map_err(|error| {
            CliFailure::new(
                1,
                format!(
                    "could not create steward state {}: {error}",
                    parent.display()
                ),
            )
        })?;
    }
    let encode = |error: serde_json::Error| {
        CliFailure::new(1, format!("could not encode steward ledger: {error}"))
    };
    // Outside a scoped pass: the ledger as held, under no extra lock.
    let scoped = is_scoped(path);
    let (payload, ours, _write_lock) = if scoped {
        let ours = serde_json::to_value(ledger).map_err(encode)?;
        let lock = acquire_write_lock(path, lock_wait)?;
        let payload =
            serde_json::to_vec_pretty(&publishable(path, ledger, &ours)?).map_err(encode)?;
        (payload, Some(ours), Some(lock))
    } else {
        (
            serde_json::to_vec_pretty(ledger).map_err(encode)?,
            None,
            None,
        )
    };
    let temp = path.with_extension("json.tmp");
    let mut file = OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .open(&temp)
        .map_err(|error| {
            CliFailure::new(
                1,
                format!("could not open steward ledger {}: {error}", temp.display()),
            )
        })?;
    file.write_all(&payload).map_err(|error| {
        CliFailure::new(
            1,
            format!("could not write steward ledger {}: {error}", temp.display()),
        )
    })?;
    file.sync_all().map_err(|error| {
        CliFailure::new(
            1,
            format!("could not sync steward ledger {}: {error}", temp.display()),
        )
    })?;
    replace_file_with_windows_retry(&temp, path).map_err(|error| {
        CliFailure::new(
            1,
            format!(
                "could not publish steward ledger {}: {error}",
                path.display()
            ),
        )
    })?;
    #[cfg(not(windows))]
    sync_parent_directory(path)?;
    #[cfg(windows)]
    sync_parent_directory(path);
    if let Some(ours) = ours {
        *ledger
            .baseline
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(ours);
    }
    Ok(())
}

#[cfg(not(windows))]
fn sync_parent_directory(path: &Path) -> Result<(), CliFailure> {
    let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    else {
        return Ok(());
    };
    fs::File::open(parent)
        .and_then(|directory| directory.sync_all())
        .map_err(|error| {
            CliFailure::new(
                1,
                format!(
                    "could not sync steward state directory {}: {error}",
                    parent.display()
                ),
            )
        })
}

#[cfg(windows)]
fn sync_parent_directory(_path: &Path) {
    // Windows does not support opening a directory with std::fs::File for
    // sync_all(). The temp file itself is flushed before the atomic replace.
}
