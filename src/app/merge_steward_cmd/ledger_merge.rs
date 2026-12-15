//! Three-way merge of the steward ledger, so passes for different
//! repositories can write the one `merge-steward.json` without losing each
//! other's entries.
//!
//! A pass loads the ledger and remembers what it loaded (`base`). When it
//! saves, `merge` takes what it holds now (`ours`) and what is on disk (`disk`,
//! possibly written by another pass since the load) and applies only the
//! pass's own changes onto the disk copy:
//!
//! - an object key the pass added or changed is set; one it removed is removed;
//! - nested objects merge key by key, so two repositories' entries in one map
//!   (and the shared maps such as `rate_limit_cooldowns`) never overwrite each
//!   other;
//! - an array merges as a set: elements the pass added are appended, elements
//!   it removed are removed, the rest of the disk copy is kept;
//! - anything else the pass changed is taken from the pass.
//!
//! What the pass did not change is taken from disk, so another pass's work is
//! never reverted. An entry another pass removed stays removed, even if this
//! pass changed it. When the pass and another writer changed the same leaf, the
//! pass wins: each repository owns its own keys, and only the shared fields can
//! meet, and they merge by key.

use serde_json::{Map, Value};

/// The ledger to publish: `disk` with this pass's changes (`base` to `ours`)
/// applied.
pub(super) fn merge(base: &Value, ours: &Value, disk: &Value) -> Value {
    if ours == base {
        return disk.clone();
    }
    if disk == base {
        return ours.clone();
    }
    match (base, ours, disk) {
        (Value::Object(base), Value::Object(ours), Value::Object(disk)) => {
            Value::Object(merge_objects(base, ours, disk))
        }
        (Value::Array(base), Value::Array(ours), Value::Array(disk)) => {
            Value::Array(merge_arrays(base, ours, disk))
        }
        _ => ours.clone(),
    }
}

fn merge_objects(
    base: &Map<String, Value>,
    ours: &Map<String, Value>,
    disk: &Map<String, Value>,
) -> Map<String, Value> {
    let mut merged = disk.clone();
    for (key, mine) in ours {
        match (base.get(key), disk.get(key)) {
            (Some(was), _) if was == mine => {}
            (Some(was), Some(there)) => {
                merged.insert(key.clone(), merge(was, mine, there));
            }
            (Some(was), None) => {
                // Another pass removed it. A removal wins over this pass's
                // change to the same entry (a key that is gone is not brought
                // back), except that a whole map missing from disk is just
                // an empty map: the file omits empty ones.
                if matches!(was, Value::Object(_) | Value::Array(_)) {
                    let gone = empty_like(was);
                    merged.insert(key.clone(), merge(was, mine, &gone));
                }
            }
            (None, Some(there)) => {
                // Both sides added the key: merge it as if it began empty.
                merged.insert(key.clone(), merge(&empty_like(mine), mine, there));
            }
            _ => {
                merged.insert(key.clone(), mine.clone());
            }
        }
    }
    for key in base.keys() {
        if !ours.contains_key(key) {
            merged.remove(key);
        }
    }
    merged
}

fn empty_like(value: &Value) -> Value {
    match value {
        Value::Object(_) => Value::Object(Map::new()),
        Value::Array(_) => Value::Array(Vec::new()),
        other => other.clone(),
    }
}

fn merge_arrays(base: &[Value], ours: &[Value], disk: &[Value]) -> Vec<Value> {
    let removed = |item: &Value| base.contains(item) && !ours.contains(item);
    let mut merged: Vec<Value> = disk.iter().filter(|item| !removed(item)).cloned().collect();
    for item in ours {
        if !base.contains(item) && !merged.contains(item) {
            merged.push(item.clone());
        }
    }
    merged
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_pass_that_changed_nothing_keeps_what_another_pass_wrote() {
        let base = json!({"dwell": {"a/x": 1}});
        let disk = json!({"dwell": {"a/x": 1, "b/y": 2}});
        assert_eq!(merge(&base, &base, &disk), disk);
    }

    #[test]
    fn two_repositories_entries_in_one_map_both_survive() {
        let base = json!({"dwell": {}, "audit": []});
        let ours = json!({"dwell": {"a/x": 1}, "audit": [{"n": 1}]});
        let disk = json!({"dwell": {"b/y": 2}, "audit": [{"n": 2}]});
        assert_eq!(
            merge(&base, &ours, &disk),
            json!({"dwell": {"a/x": 1, "b/y": 2}, "audit": [{"n": 2}, {"n": 1}]})
        );
    }

    #[test]
    fn a_removal_applies_and_another_passes_entry_stays() {
        let base = json!({"m": {"a/x": 1, "a/z": 3}});
        let ours = json!({"m": {"a/z": 3}});
        let disk = json!({"m": {"a/x": 1, "a/z": 3, "b/y": 2}});
        assert_eq!(
            merge(&base, &ours, &disk),
            json!({"m": {"a/z": 3, "b/y": 2}})
        );
    }

    #[test]
    fn a_key_both_passes_added_merges_member_by_member() {
        let base = json!({});
        let ours = json!({"rate_limit_cooldowns": {"k1": 1}});
        let disk = json!({"rate_limit_cooldowns": {"k2": 2}});
        assert_eq!(
            merge(&base, &ours, &disk),
            json!({"rate_limit_cooldowns": {"k1": 1, "k2": 2}})
        );
    }

    #[test]
    fn array_elements_the_pass_removed_are_removed_and_others_kept() {
        let base = json!({"q": [1, 2, 3]});
        let ours = json!({"q": [1, 3, 4]});
        let disk = json!({"q": [1, 2, 3, 9]});
        assert_eq!(merge(&base, &ours, &disk), json!({"q": [1, 3, 9, 4]}));
    }

    #[test]
    fn an_entry_another_pass_removed_is_not_brought_back_by_a_change() {
        let base = json!({"m": {"k": 1, "j": 1}});
        let ours = json!({"m": {"k": 2, "j": 1}});
        let disk = json!({"m": {"j": 1}});
        assert_eq!(merge(&base, &ours, &disk), json!({"m": {"j": 1}}));
    }

    #[test]
    fn a_map_missing_from_disk_is_an_empty_map_not_a_removal() {
        let base = json!({"m": {"k": 1}});
        let ours = json!({"m": {"k": 1, "new": 2}});
        let disk = json!({});
        assert_eq!(merge(&base, &ours, &disk), json!({"m": {"new": 2}}));
    }

    #[test]
    fn the_pass_wins_a_leaf_both_changed() {
        let base = json!({"m": {"k": 1}});
        let ours = json!({"m": {"k": 2}});
        let disk = json!({"m": {"k": 3}});
        assert_eq!(merge(&base, &ours, &disk), json!({"m": {"k": 2}}));
    }
}
