//! The default properties every stored edge carries.
//!
//! Port of the property half of Python's edge preparation, which
//! `add_data_points` runs over every edge it writes:
//!
//! - `_create_edge_properties` (`cognee/modules/graph/utils/get_graph_from_model.py`)
//!   writes `source_node_id`, `target_node_id`, `relationship_name` and
//!   `updated_at` (`%Y-%m-%d %H:%M:%S`, UTC), then the edge's
//!   `Edge.to_properties()`, which always holds `relationship_type` (an edge
//!   field's `Edge` is filled with the field name, or the relationship name it
//!   was given);
//! - `ensure_default_edge_properties`
//!   (`cognee/modules/graph/utils/prepare_edges_for_storage.py`) then adds
//!   `edge_object_id` (`generate_edge_object_id(source, target, relationship)`)
//!   and `feedback_weight = 0.5`.
//!
//! So a Python edge holds these seven keys plus `edge_text`. The `edge_text`
//! default needs the endpoints' labels and is stamped by the caller (see
//! `cognee_cognify::graph_extraction::ensure_default_edge_text`).
//!
//! [`ensure_default_edge_properties`] fills each key **only when absent**, so
//! a writer that already chose a value (an `edge_text`, a `relationship_type`
//! that differs from the name, a weight memify moved) keeps it.

use std::borrow::Cow;
use std::collections::HashMap;

use chrono::{DateTime, Utc};
use cognee_utils::id_generation::generate_edge_object_id;
use serde_json::{Value, json};

use crate::EdgeData;

/// `source_node_id`: the source id as a string.
pub const SOURCE_NODE_ID_KEY: &str = "source_node_id";
/// `target_node_id`: the target id as a string.
pub const TARGET_NODE_ID_KEY: &str = "target_node_id";
/// `relationship_name`: the edge's name.
pub const RELATIONSHIP_NAME_KEY: &str = "relationship_name";
/// `relationship_type`: Python's `Edge.relationship_type`, the relationship
/// name unless the writer set another.
pub const RELATIONSHIP_TYPE_KEY: &str = "relationship_type";
/// `updated_at`: when the edge was prepared, in [`EDGE_UPDATED_AT_FORMAT`].
pub const UPDATED_AT_KEY: &str = "updated_at";
/// `edge_object_id`: the stable id feedback addresses the edge by.
pub const EDGE_OBJECT_ID_KEY: &str = "edge_object_id";
/// `feedback_weight`: the edge's feedback weight, a JSON number.
pub const FEEDBACK_WEIGHT_KEY: &str = "feedback_weight";

/// The `feedback_weight` an edge starts with (Python's default `0.5`).
pub const DEFAULT_EDGE_FEEDBACK_WEIGHT: f64 = 0.5;

/// Python's `datetime.now(timezone.utc).strftime("%Y-%m-%d %H:%M:%S")`.
pub const EDGE_UPDATED_AT_FORMAT: &str = "%Y-%m-%d %H:%M:%S";

/// `at` as an edge `updated_at` value ([`EDGE_UPDATED_AT_FORMAT`]).
pub fn edge_updated_at(at: DateTime<Utc>) -> String {
    at.format(EDGE_UPDATED_AT_FORMAT).to_string()
}

/// The current time as an edge `updated_at` value.
///
/// One value per write batch: Python computes it per edge, but every edge of
/// a batch is prepared within the same second or two, and one value keeps an
/// edge's graph copy and its ledger row's `attributes` identical.
pub fn edge_updated_at_now() -> String {
    edge_updated_at(Utc::now())
}

/// Fill the default properties of one edge's property map, each only when
/// absent. `source`, `target` and `relationship_name` are the edge's own
/// endpoints and name, as the graph stores them.
pub fn ensure_default_edge_property_map(
    source: &str,
    target: &str,
    relationship_name: &str,
    properties: &mut HashMap<Cow<'static, str>, Value>,
    updated_at: &str,
) {
    let mut fill = |key: &'static str, value: &dyn Fn() -> Value| {
        properties.entry(Cow::Borrowed(key)).or_insert_with(value);
    };
    fill(SOURCE_NODE_ID_KEY, &|| json!(source));
    fill(TARGET_NODE_ID_KEY, &|| json!(target));
    fill(RELATIONSHIP_NAME_KEY, &|| json!(relationship_name));
    fill(RELATIONSHIP_TYPE_KEY, &|| json!(relationship_name));
    fill(UPDATED_AT_KEY, &|| json!(updated_at));
    fill(EDGE_OBJECT_ID_KEY, &|| {
        json!(generate_edge_object_id(source, target, relationship_name).to_string())
    });
    fill(FEEDBACK_WEIGHT_KEY, &|| json!(DEFAULT_EDGE_FEEDBACK_WEIGHT));
}

/// [`ensure_default_edge_property_map`] over every edge of `edges`.
pub fn ensure_default_edge_properties(edges: &mut [EdgeData], updated_at: &str) {
    for (source, target, relationship_name, properties) in edges {
        ensure_default_edge_property_map(source, target, relationship_name, properties, updated_at);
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
    use std::collections::BTreeSet;

    const SOURCE: &str = "2b4d1c3e-5f60-5a7b-8c9d-0e1f2a3b4c5d";
    const TARGET: &str = "7f6e5d4c-3b2a-5190-8a7b-6c5d4e3f2a1b";

    fn edge(relationship: &str, properties: HashMap<Cow<'static, str>, Value>) -> EdgeData {
        (
            SOURCE.to_string(),
            TARGET.to_string(),
            relationship.to_string(),
            properties,
        )
    }

    /// Every key Python's `_create_edge_properties` +
    /// `ensure_default_edge_properties` leave on an edge, `edge_text` aside.
    #[test]
    fn a_bare_edge_gets_pythons_seven_default_keys() {
        let mut edges = vec![edge("works_at", HashMap::new())];
        ensure_default_edge_properties(&mut edges, "2026-12-03 10:11:12");
        let properties = &edges[0].3;
        let keys: BTreeSet<&str> = properties.keys().map(|key| key.as_ref()).collect();
        assert_eq!(
            keys,
            BTreeSet::from([
                "edge_object_id",
                "feedback_weight",
                "relationship_name",
                "relationship_type",
                "source_node_id",
                "target_node_id",
                "updated_at",
            ])
        );
        assert_eq!(properties["source_node_id"], json!(SOURCE));
        assert_eq!(properties["target_node_id"], json!(TARGET));
        assert_eq!(properties["relationship_name"], json!("works_at"));
        assert_eq!(properties["relationship_type"], json!("works_at"));
        assert_eq!(properties["updated_at"], json!("2026-12-03 10:11:12"));
        assert_eq!(properties["feedback_weight"], json!(0.5));
        assert!(properties["feedback_weight"].is_f64());
    }

    /// Values computed with Python's `generate_edge_object_id` at cognee
    /// `origin/dev` 1a4862999.
    #[test]
    fn edge_object_id_matches_python() {
        let mut edges = vec![
            edge("works_at", HashMap::new()),
            edge("Founded By's", HashMap::new()),
        ];
        ensure_default_edge_properties(&mut edges, "now");
        assert_eq!(
            edges[0].3["edge_object_id"],
            json!("c5996d4a-c62f-5f0b-a240-b42d7ed7781e")
        );
        assert_eq!(
            edges[1].3["edge_object_id"],
            json!("3eb2e7cc-e8c9-59e1-8745-72483e031797")
        );
    }

    #[test]
    fn present_keys_are_kept() {
        let mut edges = vec![edge(
            "contains",
            HashMap::from([
                (Cow::Borrowed("relationship_type"), json!("mentions")),
                (Cow::Borrowed("feedback_weight"), json!(0.9)),
                (Cow::Borrowed("updated_at"), json!("earlier")),
                (Cow::Borrowed("edge_object_id"), json!("kept")),
                (Cow::Borrowed("edge_text"), json!("A chunk mentions Alice.")),
            ]),
        )];
        ensure_default_edge_properties(&mut edges, "later");
        let properties = &edges[0].3;
        assert_eq!(properties["relationship_type"], json!("mentions"));
        assert_eq!(properties["feedback_weight"], json!(0.9));
        assert_eq!(properties["updated_at"], json!("earlier"));
        assert_eq!(properties["edge_object_id"], json!("kept"));
        assert_eq!(properties["edge_text"], json!("A chunk mentions Alice."));
        assert_eq!(properties["relationship_name"], json!("contains"));
    }

    #[test]
    fn updated_at_uses_pythons_format() {
        let at = DateTime::parse_from_rfc3339("2026-12-03T09:08:07.654321Z")
            .unwrap()
            .with_timezone(&Utc);
        assert_eq!(edge_updated_at(at), "2026-12-03 09:08:07");
    }
}
