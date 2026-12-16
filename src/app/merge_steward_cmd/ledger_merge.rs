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
//! - an array merges as a multiset: occurrences the pass added are appended,
//!   occurrences it removed are removed, the rest of the disk copy is kept;
//!   equal elements are distinct entries (two audit events can be identical);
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
    merge_value(base, ours, disk, true)
}

fn merge_value(base: &Value, ours: &Value, disk: &Value, omitted_collections: bool) -> Value {
    if ours == base {
        return disk.clone();
    }
    if disk == base {
        return ours.clone();
    }
    match (base, ours, disk) {
        (Value::Object(base), Value::Object(ours), Value::Object(disk)) => {
            Value::Object(merge_objects(base, ours, disk, omitted_collections))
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
    omitted_collections: bool,
) -> Map<String, Value> {
    let mut merged = disk.clone();
    for (key, mine) in ours {
        match (base.get(key), disk.get(key)) {
            (Some(was), _) if was == mine => {}
            (Some(was), Some(there)) => {
                merged.insert(key.clone(), merge_value(was, mine, there, false));
            }
            (Some(was), None) => {
                // A top-level collection missing from disk is an omitted
                // empty field, not a deletion of the whole field.
                if omitted_collections && is_collection(was) {
                    let gone = empty_like(was);
                    merged.insert(key.clone(), merge_value(was, mine, &gone, false));
                }
            }
            (None, Some(there)) => {
                // Both sides added the key. Collections merge member by
                // member; a scalar is owned by the saving writer.
                let value = if is_collection(mine) {
                    merge_value(&empty_like(mine), mine, there, false)
                } else {
                    mine.clone()
                };
                merged.insert(key.clone(), value);
            }
            _ => {
                merged.insert(key.clone(), mine.clone());
            }
        }
    }
    for key in base.keys() {
        if !ours.contains_key(key) {
            if omitted_collections && is_collection(&base[key]) {
                let empty = empty_like(&base[key]);
                if let Some(there) = disk.get(key) {
                    merged.insert(key.clone(), merge_value(&base[key], &empty, there, false));
                } else {
                    merged.insert(key.clone(), empty);
                }
            } else {
                merged.remove(key);
            }
        }
    }
    merged
}

fn is_collection(value: &Value) -> bool {
    matches!(value, Value::Object(_) | Value::Array(_))
}

fn empty_like(value: &Value) -> Value {
    match value {
        Value::Object(_) => Value::Object(Map::new()),
        Value::Array(_) => Value::Array(Vec::new()),
        other => other.clone(),
    }
}

fn merge_arrays(base: &[Value], ours: &[Value], disk: &[Value]) -> Vec<Value> {
    // Arrays are multisets: equal elements are distinct entries (two audit
    // events can match in every field). The pass removed `base - ours`
    // occurrences of an element and added `ours - base` of them.
    let count = |items: &[Value], item: &Value| items.iter().filter(|other| *other == item).count();
    let mut to_remove: Vec<(&Value, usize)> = Vec::new();
    for item in base {
        if !to_remove.iter().any(|(seen, _)| *seen == item) {
            let gone = count(base, item).saturating_sub(count(ours, item));
            if gone > 0 {
                to_remove.push((item, gone));
            }
        }
    }
    // Drop the oldest (first) occurrences on disk, as a pass trims from the front.
    let mut merged: Vec<Value> = Vec::with_capacity(disk.len() + ours.len());
    for item in disk {
        if let Some((_, left)) = to_remove
            .iter_mut()
            .find(|(seen, left)| *left > 0 && *seen == item)
        {
            *left -= 1;
        } else {
            merged.push(item.clone());
        }
    }
    // Append the newest (last) occurrences the pass added, in its order: walk
    // `ours` from the end and keep an occurrence while its element still has
    // additions left.
    let mut left: Vec<(&Value, usize)> = Vec::new();
    let mut appended: Vec<&Value> = Vec::new();
    for item in ours.iter().rev() {
        let index = if let Some(index) = left.iter().position(|(seen, _)| *seen == item) {
            index
        } else {
            left.push((item, count(ours, item).saturating_sub(count(base, item))));
            left.len() - 1
        };
        if left[index].1 > 0 {
            left[index].1 -= 1;
            appended.push(item);
        }
    }
    merged.extend(appended.into_iter().rev().cloned());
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
    fn an_omitted_empty_map_keeps_another_passes_new_entry() {
        let base = json!({"held_posted_at": {"a": 1}});
        let ours = json!({});
        let disk = json!({"held_posted_at": {"a": 1, "b": 2}});
        assert_eq!(
            merge(&base, &ours, &disk),
            json!({"held_posted_at": {"b": 2}})
        );
    }

    #[test]
    fn deleting_an_object_record_does_not_recreate_an_empty_record() {
        let base = json!({"m": {"k": {"count": 1}}});
        let ours = json!({"m": {"k": {"count": 2}}});
        let disk = json!({"m": {}});
        assert_eq!(merge(&base, &ours, &disk), json!({"m": {}}));
    }

    #[test]
    fn a_scalar_added_by_both_passes_is_owned_by_the_saving_pass() {
        let base = json!({});
        let ours = json!({"new": 2});
        let disk = json!({"new": 3});
        assert_eq!(merge(&base, &ours, &disk), json!({"new": 2}));
    }

    #[test]
    fn the_pass_wins_a_leaf_both_changed() {
        let base = json!({"m": {"k": 1}});
        let ours = json!({"m": {"k": 2}});
        let disk = json!({"m": {"k": 3}});
        assert_eq!(merge(&base, &ours, &disk), json!({"m": {"k": 2}}));
    }

    #[test]
    fn an_element_both_sides_added_is_kept_twice() {
        let base = json!({"audit": [], "n": 0});
        let ours = json!({"audit": [{"e": 1}], "n": 0});
        let disk = json!({"audit": [{"e": 1}], "n": 1});
        assert_eq!(
            merge(&base, &ours, &disk),
            json!({"audit": [{"e": 1}, {"e": 1}], "n": 1})
        );
    }

    #[test]
    fn a_repeat_of_an_element_already_in_base_is_an_addition() {
        let base = json!({"q": [7]});
        let ours = json!({"q": [7, 7]});
        let disk = json!({"q": [7, 8]});
        assert_eq!(merge(&base, &ours, &disk), json!({"q": [7, 8, 7]}));
    }

    #[test]
    fn removing_one_occurrence_removes_only_one() {
        let base = json!({"q": [5, 5, 5]});
        let ours = json!({"q": [5, 5]});
        let disk = json!({"q": [5, 5, 5, 9]});
        assert_eq!(merge(&base, &ours, &disk), json!({"q": [5, 5, 9]}));
    }
}
