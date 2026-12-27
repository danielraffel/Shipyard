//! Where the waits are stored.
//!
//! An older Shipyard kept them in `wait-registry.json`, and drops every field
//! it does not know when it writes that file. So they have moved to a file it
//! never opens, and the old one is left as something it refuses to read: it
//! then neither rewrites the waits nor sends for them.

use std::io::ErrorKind;
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::Registry;

pub(crate) const FILE: &str = "wait-registry-v2.json";
pub(crate) const OLD_FILE: &str = "wait-registry.json";
/// Raise it with every new field or wait condition: a binary that does not know
/// them refuses the file, where it would otherwise drop them.
const FORMAT: u32 = 2;

/// The old file after the move. An older Shipyard needs a number for `next`,
/// and its error quotes this text.
#[derive(Deserialize, Serialize)]
struct Moved {
    next: String,
    /// The waits, until the new file is written.
    moved: Option<Registry>,
}

const MOVED: &str = "the waits are now in wait-registry-v2.json: this Shipyard is older than \
                     the installed one, so restart it";

#[derive(Default, Deserialize)]
#[serde(default)]
struct Head {
    format: u32,
}

fn bytes(dir: &Path, name: &str) -> Result<Option<Vec<u8>>, String> {
    match std::fs::read(dir.join(name)) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.to_string()),
    }
}

fn current(dir: &Path) -> Result<Option<Registry>, String> {
    let Some(bytes) = bytes(dir, FILE)? else {
        return Ok(None);
    };
    let head: Head = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
    if head.format > FORMAT {
        return Err(format!(
            "{FILE} was written by a newer Shipyard (format {}, this one knows {FORMAT}): restart \
             this one",
            head.format
        ));
    }
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|e| e.to_string())
}

pub(super) fn read(dir: &Path) -> Result<Registry, String> {
    if let Some(registry) = current(dir)? {
        return Ok(registry);
    }
    let Some(old) = bytes(dir, OLD_FILE)? else {
        return Ok(Registry::default());
    };
    let waits = match serde_json::from_slice::<Moved>(&old) {
        Ok(moved) => moved.moved,
        Err(_) => Some(serde_json::from_slice(&old).map_err(|e| e.to_string())?),
    };
    match waits {
        Some(registry) => Ok(registry),
        // Moved after the first look.
        None => Ok(current(dir)?.unwrap_or_default()),
    }
}

/// Store the registry. The caller holds the lock, which older binaries take
/// too, and has read the registry under it.
pub(super) fn write(dir: &Path, registry: &Registry) -> Result<(), String> {
    let put = |name: &str, value: &Value| {
        crate::durable_file::replace_json(&dir.join(name), value, true).map_err(|e| e.to_string())
    };
    let mut value = serde_json::to_value(registry).map_err(|e| e.to_string())?;
    value["format"] = FORMAT.into();
    put(FILE, &value)
}

/// Move the waits out of the old file, once. A crash between two steps leaves
/// them readable, and out of an older binary's reach.
pub(super) fn move_old(dir: &Path) -> Result<(), String> {
    if dir.join(FILE).try_exists().map_err(|e| e.to_string())? {
        return Ok(());
    }
    let mark = |moved| {
        let next = MOVED.to_owned();
        crate::durable_file::replace_json(&dir.join(OLD_FILE), &Moved { next, moved }, true)
            .map_err(|e| e.to_string())
    };
    let registry = read(dir)?;
    mark(Some(registry))?;
    write(dir, &read(dir)?)?;
    mark(None)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::super::{PrState, Wait, edit, load, register};
    use super::*;

    /// What an older Shipyard reads the file as.
    #[derive(Debug, Deserialize)]
    #[allow(dead_code)]
    struct Older {
        next: u64,
        waits: BTreeMap<u64, Value>,
        agents: BTreeMap<String, Value>,
    }

    fn wait() -> Wait {
        Wait::new(
            "o/r#7",
            "pr",
            Some(PrState::Merged),
            "S1".to_owned(),
            "Go on".to_owned(),
            4,
        )
        .expect("wait")
    }

    fn old_file(dir: &Path) {
        let mut waits = BTreeMap::new();
        waits.insert(4, wait());
        let old = serde_json::json!({"next": 4, "waits": waits, "agents": {}});
        std::fs::write(dir.join(OLD_FILE), old.to_string()).expect("write");
    }

    #[test]
    fn waits_move_once_and_an_older_binary_refuses_what_is_left() {
        let dir = tempfile::tempdir().expect("temp");
        let old = || std::fs::read(dir.path().join(OLD_FILE)).expect("old file");
        old_file(dir.path());
        assert!(serde_json::from_slice::<Older>(&old()).is_ok());
        assert_eq!(load(dir.path()).expect("before the move").waits.len(), 1);
        assert_eq!(register(dir.path(), wait()), Ok(5));
        let left = old();
        let refused = serde_json::from_slice::<Older>(&left).expect_err("refused");
        assert!(refused.to_string().contains("restart it"), "{refused}");
        assert_eq!(register(dir.path(), wait()), Ok(6));
        assert_eq!(old(), left, "moved once");
        let ids: Vec<u64> = load(dir.path()).expect("moved").waits.into_keys().collect();
        assert_eq!(ids, [4, 5, 6]);
    }

    /// Nothing recorded yet: an older binary must not start a file of its own.
    #[test]
    fn a_new_registry_leaves_a_refused_old_file() {
        let dir = tempfile::tempdir().expect("temp");
        assert_eq!(register(dir.path(), wait()), Ok(1));
        let left = std::fs::read(dir.path().join(OLD_FILE)).expect("old file");
        assert!(serde_json::from_slice::<Older>(&left).is_err());
    }

    /// Format 1 knows no lease: that binary would drop it, and send too.
    #[test]
    fn a_binary_without_leases_refuses_the_file() {
        let dir = tempfile::tempdir().expect("temp");
        register(dir.path(), wait()).expect("wait");
        let bytes = std::fs::read(dir.path().join(FILE)).expect("file");
        let head: Head = serde_json::from_slice(&bytes).expect("head");
        assert!(head.format > 1, "format {}", head.format);
    }

    #[test]
    fn a_crash_during_the_move_loses_nothing() {
        let dir = tempfile::tempdir().expect("temp");
        old_file(dir.path());
        register(dir.path(), wait()).expect("moved");
        let half = Moved {
            next: MOVED.to_owned(),
            moved: Some(load(dir.path()).expect("registry")),
        };
        std::fs::remove_file(dir.path().join(FILE)).expect("remove");
        std::fs::write(
            dir.path().join(OLD_FILE),
            serde_json::to_vec(&half).expect("json"),
        )
        .expect("write");
        assert_eq!(load(dir.path()).expect("read").waits.len(), 2);
        assert_eq!(register(dir.path(), wait()), Ok(6));
        assert_eq!(load(dir.path()).expect("moved").waits.len(), 3);
    }

    #[test]
    fn a_file_from_a_newer_binary_is_refused_and_left_alone() {
        let dir = tempfile::tempdir().expect("temp");
        let path = dir.path().join(FILE);
        let newer = format!(r#"{{"format": {}, "waits": "changed"}}"#, FORMAT + 1);
        std::fs::write(&path, &newer).expect("write");
        let error = edit(dir.path(), |_| Ok(())).expect_err("refused");
        assert!(error.contains("newer Shipyard"), "{error}");
        assert_eq!(std::fs::read_to_string(&path).expect("read"), newer);
    }
}
