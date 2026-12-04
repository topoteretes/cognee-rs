//! Properties `improve()` learns on stored elements, kept across upserts.
//!
//! Port of Python's `LEARNED_NODE_PROPERTIES` / `LEARNED_EDGE_PROPERTIES`
//! (`cognee/infrastructure/databases/graph/ladybug/adapter.py`, commit
//! `07c010856` "Keep learned feedback weights across graph upserts").
//!
//! `improve()` writes these onto stored nodes and edges after ingestion: the
//! feedback weights and, on nodes, the truth-subspace state. A data point only
//! ever carries their defaults (`feedback_weight = 0.5`, no truth state), so a
//! re-add of an existing element — the same entity extracted from a new
//! document, a structural edge (`is_a`, `contains`, `is_part_of`,
//! `made_from`) or a custom-schema edge cognify writes again on every run —
//! must keep the stored value instead of resetting it. Every adapter whose
//! upsert replaces the whole property blob therefore carries these keys of
//! the stored blob into the new one: **a stored learned value wins over the
//! incoming one**, every other property is rewritten as before, and a new
//! element keeps what it was written with.

use serde_json::{Map, Value};

use crate::edge_properties::FEEDBACK_WEIGHT_KEY;

/// `truth_alignment`: a node's truth-subspace alignment (a JSON array).
pub const TRUTH_ALIGNMENT_KEY: &str = "truth_alignment";
/// `truth_epoch`: the truth-subspace epoch a node's alignment was built at.
pub const TRUTH_EPOCH_KEY: &str = "truth_epoch";

/// The node properties a re-add keeps (Python `LEARNED_NODE_PROPERTIES`).
pub const LEARNED_NODE_PROPERTIES: &[&str] =
    &[FEEDBACK_WEIGHT_KEY, TRUTH_ALIGNMENT_KEY, TRUTH_EPOCH_KEY];

/// The edge properties a re-add keeps (Python `LEARNED_EDGE_PROPERTIES`).
pub const LEARNED_EDGE_PROPERTIES: &[&str] = &[FEEDBACK_WEIGHT_KEY];

/// The `keys` a stored property map holds, with their stored values. A key
/// the map does not hold is left out (Python `if key in learned`), so a
/// stored JSON `null` is kept as one.
pub fn learned_of(stored: &Map<String, Value>, keys: &[&str]) -> Map<String, Value> {
    keys.iter()
        .filter_map(|key| {
            stored
                .get(*key)
                .map(|value| ((*key).to_string(), value.clone()))
        })
        .collect()
}

/// [`learned_of`] a stored JSON blob. A blob that is not a JSON object holds
/// nothing learned.
pub fn learned_of_json(stored: &str, keys: &[&str]) -> Map<String, Value> {
    match serde_json::from_str::<Value>(stored) {
        Ok(Value::Object(map)) => learned_of(&map, keys),
        _ => Map::new(),
    }
}

/// Write the `learned` values over `incoming` (Python `_with_learned`): the
/// stored value wins.
pub fn keep_learned(incoming: &mut Map<String, Value>, learned: &Map<String, Value>) {
    for (key, value) in learned {
        incoming.insert(key.clone(), value.clone());
    }
}

/// [`keep_learned`] on a JSON blob: `properties` with the `learned` values
/// written over it, re-serialized. Returns `properties` unchanged when there
/// is nothing learned or it is not a JSON object.
pub fn with_learned_json(
    properties: &str,
    learned: &Map<String, Value>,
) -> Result<String, serde_json::Error> {
    if learned.is_empty() {
        return Ok(properties.to_string());
    }
    match serde_json::from_str::<Value>(properties)? {
        Value::Object(mut map) => {
            keep_learned(&mut map, learned);
            serde_json::to_string(&Value::Object(map))
        }
        _ => Ok(properties.to_string()),
    }
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code — panics are acceptable failures"
)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_key_lists_are_pythons() {
        assert_eq!(
            LEARNED_NODE_PROPERTIES,
            ["feedback_weight", "truth_alignment", "truth_epoch"]
        );
        assert_eq!(LEARNED_EDGE_PROPERTIES, ["feedback_weight"]);
    }

    #[test]
    fn a_stored_learned_value_wins_and_the_rest_is_rewritten() {
        let stored = r#"{"feedback_weight": 0.9, "truth_epoch": 3, "description": "old"}"#;
        let learned = learned_of_json(stored, LEARNED_NODE_PROPERTIES);
        assert_eq!(
            Value::Object(learned.clone()),
            json!({"feedback_weight": 0.9, "truth_epoch": 3})
        );
        let incoming = r#"{"feedback_weight": 0.5, "description": "new"}"#;
        let merged: Value =
            serde_json::from_str(&with_learned_json(incoming, &learned).unwrap()).unwrap();
        assert_eq!(
            merged,
            json!({"feedback_weight": 0.9, "truth_epoch": 3, "description": "new"})
        );
    }

    #[test]
    fn nothing_learned_leaves_the_blob_as_it_is() {
        let incoming = r#"{"b":1,"a":2}"#;
        assert_eq!(with_learned_json(incoming, &Map::new()).unwrap(), incoming);
        assert!(learned_of_json("not json", LEARNED_EDGE_PROPERTIES).is_empty());
        assert!(learned_of_json("[1]", LEARNED_EDGE_PROPERTIES).is_empty());
        let stored = json!({"feedback_weight": null});
        assert_eq!(
            learned_of(stored.as_object().unwrap(), LEARNED_EDGE_PROPERTIES)["feedback_weight"],
            Value::Null,
            "a stored key is kept whatever its value, as in Python"
        );
    }
}
