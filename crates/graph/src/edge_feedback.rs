//! Finding edges by their `edge_object_id`, for feedback weights.
//!
//! Python addresses an edge's `feedback_weight` by the edge's
//! `edge_object_id` (`get_edge_feedback_weights` / `set_edge_feedback_weights`
//! in `cognee/infrastructure/databases/graph/ladybug/adapter.py`): the id a
//! retriever recorded in a session row's `used_graph_element_ids.edge_ids`.
//! [`GraphDBTrait::find_edges_by_object_id`] is the lookup both of them build
//! on; [`EdgeObjectIdMatcher`] is the matching rule every backend shares.
//!
//! # Edges without a stored id
//!
//! Edges written before cognify stamped Python's default edge properties
//! (SDK-1046 PR 1) carry no `edge_object_id`. A retriever records
//! `generate_edge_object_id(source, target, relationship)` for such an edge,
//! the id Python's stamp would have written, so the lookup must still find
//! it: an edge that stores **no** `edge_object_id` matches the id its own
//! triple generates. An edge that stores one is matched by that value alone,
//! as in Python, even when it differs from the generated id.
//!
//! Not every edge written since then carries one either: as in Python, the
//! DLT row edges, the web-page edges and the global context index edges are
//! written straight to the graph without the default properties (see
//! `cognee_cognify::persist`), so they stay unstamped in a graph written
//! entirely after PR 1.
//!
//! A backend reads the edges carrying one of the wanted ids first; only when
//! some id is still unmatched does it read the edges without a stored id and
//! generate theirs. That second read covers every unstamped edge of the graph,
//! so a caller with many ids resolves them in one call rather than one per id
//! group: the `improve()` feedback-weights stage resolves the edge ids of all
//! its rows once per run, then reads and writes the weights by edge key
//! ([`GraphDBTrait::get_edge_feedback_weights_by_key`],
//! [`GraphDBTrait::set_edge_feedback_weights_resolved`]). An id no edge has
//! (a deleted edge, or one in another dataset's graph) always leaves an id
//! unmatched, so it always costs that read. Writing a weight to an unstamped
//! edge also stores its id (see [`GraphDBTrait::set_edge_feedback_weights`]),
//! so each such edge is generated at most until its first weight write.
//!
//! [`GraphDBTrait::find_edges_by_object_id`]: crate::GraphDBTrait::find_edges_by_object_id
//! [`GraphDBTrait::set_edge_feedback_weights`]: crate::GraphDBTrait::set_edge_feedback_weights
//! [`GraphDBTrait::get_edge_feedback_weights_by_key`]: crate::GraphDBTrait::get_edge_feedback_weights_by_key
//! [`GraphDBTrait::set_edge_feedback_weights_resolved`]: crate::GraphDBTrait::set_edge_feedback_weights_resolved

use std::collections::{HashMap, HashSet};

use cognee_utils::id_generation::generate_edge_object_id;
use serde_json::Value;

use crate::edge_properties::{DEFAULT_EDGE_FEEDBACK_WEIGHT, EDGE_OBJECT_ID_KEY};
use crate::traits::EdgeKey;

/// An edge found by [`GraphDBTrait::find_edges_by_object_id`].
///
/// [`GraphDBTrait::find_edges_by_object_id`]: crate::GraphDBTrait::find_edges_by_object_id
#[derive(Debug, Clone, PartialEq)]
pub struct EdgeObjectMatch {
    /// The edge's `(source_id, target_id, relationship_name)`.
    pub key: EdgeKey,
    /// The edge's `feedback_weight`, [`DEFAULT_EDGE_FEEDBACK_WEIGHT`] when it
    /// stores none (see [`feedback_weight_or_default`]).
    pub feedback_weight: f64,
    /// Whether the edge stores the id under `edge_object_id`. `false` for an
    /// edge matched by the id its triple generates (see the module docs).
    pub stored_object_id: bool,
}

/// The `edge_object_id` an edge's properties store: a non-empty string, as
/// Python's `_resolve_edge_object_id` accepts. Anything else is none.
pub fn stored_edge_object_id(properties: &serde_json::Map<String, Value>) -> Option<&str> {
    stored_edge_object_id_value(properties.get(EDGE_OBJECT_ID_KEY))
}

/// [`stored_edge_object_id`] of the `edge_object_id` value itself.
pub fn stored_edge_object_id_value(value: Option<&Value>) -> Option<&str> {
    value.and_then(Value::as_str).filter(|id| !id.is_empty())
}

/// An edge's `feedback_weight` as Python reads it: a number (or a numeric
/// string, which Python's `float()` accepts), else
/// [`DEFAULT_EDGE_FEEDBACK_WEIGHT`]. A non-finite value reads as the default
/// too, since no write can store one (JSON has no infinity or NaN).
pub fn feedback_weight_or_default(value: Option<&Value>) -> f64 {
    let weight = match value {
        Some(Value::Number(number)) => number.as_f64(),
        Some(Value::String(text)) => text.trim().parse::<f64>().ok(),
        _ => None,
    };
    weight
        .filter(|weight| weight.is_finite())
        .unwrap_or(DEFAULT_EDGE_FEEDBACK_WEIGHT)
}

/// Matches candidate edges against a set of wanted `edge_object_id`s.
///
/// Feed it every candidate row with [`offer`](Self::offer): a row matches a
/// wanted id when it stores that id, or when it stores none and its triple
/// generates it. A backend offers the rows carrying a wanted id first, then,
/// if [`unmatched`](Self::unmatched) is not empty, the rows without a stored
/// id.
#[derive(Debug, Default)]
pub struct EdgeObjectIdMatcher {
    wanted: HashSet<String>,
    found: HashMap<String, EdgeObjectMatch>,
}

impl EdgeObjectIdMatcher {
    /// A matcher for the non-empty ids of `edge_object_ids`.
    pub fn new(edge_object_ids: &[String]) -> Self {
        Self {
            wanted: edge_object_ids
                .iter()
                .filter(|id| !id.is_empty())
                .cloned()
                .collect(),
            found: HashMap::new(),
        }
    }

    /// Whether there is nothing to look up.
    pub fn is_empty(&self) -> bool {
        self.wanted.is_empty()
    }

    /// The wanted ids, sorted.
    pub fn wanted(&self) -> Vec<String> {
        let mut ids: Vec<String> = self.wanted.iter().cloned().collect();
        ids.sort();
        ids
    }

    /// The wanted ids no offered row matched yet, sorted.
    pub fn unmatched(&self) -> Vec<String> {
        let mut ids: Vec<String> = self
            .wanted
            .iter()
            .filter(|id| !self.found.contains_key(*id))
            .cloned()
            .collect();
        ids.sort();
        ids
    }

    /// Offer one edge: its triple, the `edge_object_id` it stores (see
    /// [`stored_edge_object_id`]) and its `feedback_weight` value. Returns
    /// whether it matched a wanted id. The first row to match an id keeps it.
    pub fn offer(
        &mut self,
        source_id: &str,
        target_id: &str,
        relationship_name: &str,
        stored_object_id: Option<&str>,
        feedback_weight: Option<&Value>,
    ) -> bool {
        let (id, stored) = match stored_object_id {
            Some(id) => (id.to_string(), true),
            None => (
                generate_edge_object_id(source_id, target_id, relationship_name).to_string(),
                false,
            ),
        };
        if !self.wanted.contains(&id) || self.found.contains_key(&id) {
            return false;
        }
        self.found.insert(
            id,
            EdgeObjectMatch {
                key: (
                    source_id.to_string(),
                    target_id.to_string(),
                    relationship_name.to_string(),
                ),
                feedback_weight: feedback_weight_or_default(feedback_weight),
                stored_object_id: stored,
            },
        );
        true
    }

    /// The matches, by wanted id.
    pub fn finish(self) -> HashMap<String, EdgeObjectMatch> {
        self.found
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

    fn generated(source: &str, target: &str, relationship: &str) -> String {
        generate_edge_object_id(source, target, relationship).to_string()
    }

    #[test]
    fn a_stored_id_matches_by_its_value_and_a_missing_one_by_the_triple() {
        let legacy = generated("a", "b", "knows");
        let mut matcher =
            EdgeObjectIdMatcher::new(&["stamped".to_string(), legacy.clone(), String::new()]);
        assert_eq!(
            matcher.wanted(),
            vec![legacy.clone(), "stamped".to_string()]
        );

        assert!(matcher.offer("x", "y", "likes", Some("stamped"), Some(&json!(0.7))));
        assert_eq!(matcher.unmatched(), vec![legacy.clone()]);
        assert!(matcher.offer("a", "b", "knows", None, None));
        assert!(matcher.unmatched().is_empty());

        let found = matcher.finish();
        assert_eq!(
            found["stamped"],
            EdgeObjectMatch {
                key: ("x".into(), "y".into(), "likes".into()),
                feedback_weight: 0.7,
                stored_object_id: true,
            }
        );
        assert_eq!(found[&legacy].feedback_weight, DEFAULT_EDGE_FEEDBACK_WEIGHT);
        assert!(!found[&legacy].stored_object_id);
    }

    /// Python matches a stamped edge by its stored id alone: an edge whose
    /// stored id differs from its generated one is not found by the latter.
    #[test]
    fn a_stored_id_hides_the_generated_one() {
        let generated_id = generated("a", "b", "knows");
        let mut matcher = EdgeObjectIdMatcher::new(std::slice::from_ref(&generated_id));
        assert!(!matcher.offer("a", "b", "knows", Some("custom"), None));
        assert_eq!(matcher.unmatched(), vec![generated_id]);
    }

    #[test]
    fn the_weight_reads_as_python_does() {
        assert_eq!(feedback_weight_or_default(Some(&json!(0.25))), 0.25);
        assert_eq!(feedback_weight_or_default(Some(&json!(1))), 1.0);
        assert_eq!(feedback_weight_or_default(Some(&json!("0.75"))), 0.75);
        for missing in [None, Some(json!(null)), Some(json!("x")), Some(json!([1]))] {
            assert_eq!(
                feedback_weight_or_default(missing.as_ref()),
                DEFAULT_EDGE_FEEDBACK_WEIGHT,
                "{missing:?}"
            );
        }
    }

    #[test]
    fn an_empty_stored_id_counts_as_none() {
        let properties = json!({"edge_object_id": ""});
        assert_eq!(stored_edge_object_id(properties.as_object().unwrap()), None);
        let properties = json!({"edge_object_id": 7});
        assert_eq!(stored_edge_object_id(properties.as_object().unwrap()), None);
        let properties = json!({"edge_object_id": "e1"});
        assert_eq!(
            stored_edge_object_id(properties.as_object().unwrap()),
            Some("e1")
        );
    }
}
