//! JSON merge patches.
//!
//! Global and per-output JSON patches use identical semantics: objects
//! merge recursively, arrays form a deterministic union (target order
//! first, then unseen patch entries), and scalars are replaced by patch
//! values. Missing target files are created; existing targets must contain
//! valid JSON. Global patches apply first, then per-output patches in
//! output-name order, so chunks targeting one file are combined
//! deterministically. Targets are never recorded in `tack.manifest` and
//! never deleted.

use anyhow::Result;
use serde_json::Value;

/// Merge `patch` into `target` in place.
///
/// Object patches merge recursively into object targets, array patches
/// form a deterministic union with array targets (target order first,
/// then unseen patch entries), and scalar patches replace their target.
/// A patch whose shape does not match the target replaces it, following
/// JSON merge patch semantics.
pub fn merge(target: &mut Value, patch: &Value) {
    match (target, patch) {
        (Value::Object(target_map), Value::Object(patch_map)) => {
            for (key, value) in patch_map {
                match target_map.get_mut(key) {
                    Some(existing) => merge(existing, value),
                    None => {
                        target_map.insert(key.clone(), value.clone());
                    }
                }
            }
        }
        (Value::Array(target_items), Value::Array(patch_items)) => {
            for item in patch_items {
                if !target_items.contains(item) {
                    target_items.push(item.clone());
                }
            }
        }
        (target, patch) => *target = patch.clone(),
    }
}

/// Apply ordered chunks to a target file's current content.
///
/// `existing` is the parsed file content, or `None` when the target does
/// not exist yet, in which case the first chunk creates it. Because
/// merging a value with itself is a no-op, chunks can be applied uniformly
/// after creation.
pub fn apply_chunks(existing: Option<Value>, chunks: &[Value]) -> Result<Value> {
    anyhow::ensure!(!chunks.is_empty(), "no JSON patch chunks to apply");
    // A missing target is created from the first chunk; merging that chunk
    // into itself would be a no-op anyway, so the loop can treat both
    // cases uniformly afterwards.
    let start = usize::from(existing.is_none());
    let mut target = existing.unwrap_or_else(|| chunks[0].clone());
    for chunk in &chunks[start..] {
        merge(&mut target, chunk);
    }
    Ok(target)
}

/// Describe the differences a merge produces, as short deterministic
/// phrases such as `mode: "loose" -> "strict"` or `list += 1`.
///
/// JSON targets are project-owned but outside the manifest, so `tack`
/// records no previously applied state and cannot distinguish a local
/// edit from an earlier patch result. This report is the safeguard:
/// every value the merge would overwrite is visible before `sync`
/// touches the file.
pub fn describe_changes(existing: Option<&Value>, merged: &Value) -> Vec<String> {
    let mut changes = Vec::new();
    match existing {
        None => changes.push("creates the file".into()),
        Some(existing) => describe_diff(existing, merged, "", &mut changes),
    }
    changes
}

/// Recursively collect differences between `before` and `after`.
///
/// Merges never remove keys, so only additions and replacements
/// appear. Arrays are summarized by the number of appended items.
fn describe_diff(before: &Value, after: &Value, path: &str, changes: &mut Vec<String>) {
    match (before, after) {
        (Value::Object(before_map), Value::Object(after_map)) => {
            for (key, after_value) in after_map {
                let key_path = if path.is_empty() {
                    key.clone()
                } else {
                    format!("{path}.{key}")
                };
                match before_map.get(key) {
                    None => changes.push(format!("{key_path}: added")),
                    Some(before_value) => {
                        describe_diff(before_value, after_value, &key_path, changes)
                    }
                }
            }
        }
        (Value::Array(before_items), Value::Array(after_items)) => {
            let added = after_items.len() - before_items.len();
            if added > 0 {
                let label = if path.is_empty() { "array" } else { path };
                changes.push(format!("{label} += {added}"));
            }
        }
        (before, after) => {
            if before != after {
                let label = if path.is_empty() { "value" } else { path };
                changes.push(format!(
                    "{label}: {} -> {}",
                    short_value(before),
                    short_value(after)
                ));
            }
        }
    }
}

/// Render a JSON value for a change phrase, truncating long forms.
fn short_value(value: &Value) -> String {
    let rendered = value.to_string();
    if rendered.chars().count() > 32 {
        let truncated: String = rendered.chars().take(29).collect();
        format!("{truncated}...")
    } else {
        rendered
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn objects_merge_recursively() {
        let mut target = json!({"a": {"x": 1, "y": 2}, "b": true});
        merge(&mut target, &json!({"a": {"x": 9, "z": 3}, "c": "new"}));
        assert_eq!(
            target,
            json!({"a": {"x": 9, "y": 2, "z": 3}, "b": true, "c": "new"})
        );
    }

    #[test]
    fn arrays_form_a_deterministic_union() {
        let mut target = json!([1, 2, 3]);
        merge(&mut target, &json!([3, 1, 4]));
        assert_eq!(target, json!([1, 2, 3, 4]));
    }

    #[test]
    fn scalars_are_replaced() {
        let mut target = json!("old");
        merge(&mut target, &json!(7));
        assert_eq!(target, json!(7));
    }

    #[test]
    fn shape_mismatches_are_replaced() {
        // An object patch over a scalar target replaces it.
        let mut target = json!(1);
        merge(&mut target, &json!({"a": 1}));
        assert_eq!(target, json!({"a": 1}));
        // An array patch over an object target replaces it.
        let mut target = json!({"a": 1});
        merge(&mut target, &json!([1]));
        assert_eq!(target, json!([1]));
    }

    #[test]
    fn missing_targets_are_created_from_the_first_chunk() {
        let result = apply_chunks(None, &[json!({"a": 1}), json!({"b": 2})]).unwrap();
        assert_eq!(result, json!({"a": 1, "b": 2}));
    }

    #[test]
    fn chunks_apply_in_order() {
        let result = apply_chunks(
            Some(json!({"a": 1})),
            &[json!({"a": {"x": 1}}), json!({"a": {"y": 2}})],
        )
        .unwrap();
        assert_eq!(result, json!({"a": {"x": 1, "y": 2}}));
    }

    #[test]
    fn object_patch_replaces_a_scalar_target_value() {
        let result = apply_chunks(Some(json!({"a": 1})), &[json!({"a": {"x": 1}})]).unwrap();
        assert_eq!(result, json!({"a": {"x": 1}}));
    }

    #[test]
    fn describe_changes_lists_scalar_overwrites() {
        let before = json!({"mode": "loose", "keep": true});
        let after = json!({"mode": "strict", "keep": true, "enabled": false});
        let changes = describe_changes(Some(&before), &after);
        // Object keys are visited in the map's (alphabetical) order.
        assert_eq!(
            changes,
            vec!["enabled: added", r#"mode: "loose" -> "strict""#]
        );
    }

    #[test]
    fn describe_changes_counts_array_growth_and_recurses() {
        let before = json!({"nested": {"list": [1, 2], "x": 1}});
        let after = json!({"nested": {"list": [1, 2, 3, 4], "x": 2}});
        let changes = describe_changes(Some(&before), &after);
        assert_eq!(changes, vec!["nested.list += 2", "nested.x: 1 -> 2"]);
    }

    #[test]
    fn describe_changes_truncates_long_values() {
        let long = "a".repeat(40);
        let before = json!({"text": long});
        let after = json!({"text": "different but also quite long indeed yes"});
        let changes = describe_changes(Some(&before), &after);
        // A 42-character rendering (`"`, 40 letters, `"`) truncates to 29
        // characters — the opening quote and 28 letters — plus `...`.
        let truncated_head = format!("\"{}...", "a".repeat(28));
        assert_eq!(
            changes,
            vec![format!(
                "text: {truncated_head} -> \"different but also quite lon..."
            )]
        );
    }
}
