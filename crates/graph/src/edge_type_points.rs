//! Which `EdgeType_relationship_name` vector points a stored edge still maps
//! to: the read behind [`GraphDBTrait::find_edge_type_points_in_use`].
//!
//! A delete that removes edges asks this before it frees the `EdgeType` point
//! of each removed edge's retrieval text (SDK-709). It is the Rust counterpart
//! of Python's `GraphDBInterface.find_edge_texts_in_use`, with one deliberate
//! difference: the answer is keyed on the **point id**, not on the raw text.
//!
//! The point id is [`EdgeType::deterministic_id`] of the retrieval text, which
//! hashes the *normalised* text (lowercase, spaces to `_`, apostrophes
//! removed). So "Alice uses SQLite." and "alice uses sqlite." share one point,
//! and an edge with either text keeps it in use. Python compares the raw text
//! and would free that shared point while an edge still needs it (SDK-2001,
//! COG-6772). Returning point ids leaves a caller nothing to compare but ids.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};

use cognee_models::EdgeType;
use serde_json::Value;
use uuid::Uuid;

use crate::{GraphDBResult, GraphDBTrait};

/// The `EdgeType` point ids of the given retrieval texts. A blank text has no
/// point and is dropped.
///
/// Each text is taken as a retrieval text: it is trimmed and hashed, exactly as
/// [`EdgeType::point_id_for`] treats an edge's `edge_text`.
pub fn edge_type_point_ids(edge_texts: &[String]) -> HashSet<Uuid> {
    edge_texts
        .iter()
        .filter_map(|text| EdgeType::point_id_for(Some(text), ""))
        .collect()
}

/// The `EdgeType` retrieval text of one stored edge: its trimmed `edge_text`
/// when that is a non-blank JSON string, else its trimmed relationship name.
/// Empty when both are blank (such an edge has no point).
///
/// The edge's `edge_text` counts only when it is a JSON string, the reading
/// cognify's own writer and `edge_reindex` use; any other value falls back to
/// the relationship name.
pub fn stored_edge_retrieval_text(
    relationship_name: &str,
    properties: &HashMap<Cow<'static, str>, Value>,
) -> String {
    EdgeType::retrieval_text(
        properties.get("edge_text").and_then(Value::as_str),
        relationship_name,
    )
}

/// The `EdgeType` point id one stored edge maps to, or `None` when both its
/// `edge_text` and its relationship name are blank: the point of
/// [`stored_edge_retrieval_text`].
pub fn stored_edge_type_point(
    relationship_name: &str,
    properties: &HashMap<Cow<'static, str>, Value>,
) -> Option<Uuid> {
    EdgeType::point_id_for(
        properties.get("edge_text").and_then(Value::as_str),
        relationship_name,
    )
}

/// The trait default of [`GraphDBTrait::find_edge_type_points_in_use`]: reads
/// the whole graph through [`GraphDBTrait::get_graph_data`] and keeps the
/// asked points some edge maps to.
///
/// O(graph) in memory. An empty or all-blank `edge_texts` reads nothing.
pub async fn default_edge_type_points_in_use<G: GraphDBTrait + ?Sized>(
    db: &G,
    edge_texts: &[String],
) -> GraphDBResult<HashSet<Uuid>> {
    let wanted = edge_type_point_ids(edge_texts);
    if wanted.is_empty() {
        return Ok(HashSet::new());
    }
    let (_, edges) = db.get_graph_data().await?;
    Ok(points_in_use(
        &wanted,
        edges.iter().map(|(_, _, relationship_name, properties)| {
            stored_edge_type_point(relationship_name, properties)
        }),
    ))
}

/// The points of `wanted` that occur in `edge_points`. Stops reading once every
/// wanted point is found.
pub(crate) fn points_in_use(
    wanted: &HashSet<Uuid>,
    edge_points: impl IntoIterator<Item = Option<Uuid>>,
) -> HashSet<Uuid> {
    let mut in_use = HashSet::new();
    for point in edge_points.into_iter().flatten() {
        if wanted.contains(&point) {
            in_use.insert(point);
            if in_use.len() == wanted.len() {
                break;
            }
        }
    }
    in_use
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code — panics are acceptable failures"
)]
mod tests {
    use super::*;

    fn props(edge_text: Value) -> HashMap<Cow<'static, str>, Value> {
        HashMap::from([(Cow::Borrowed("edge_text"), edge_text)])
    }

    #[test]
    fn point_ids_drop_blank_texts_and_normalise() {
        let ids = edge_type_point_ids(&[
            String::new(),
            "  \t".to_string(),
            "Alice uses SQLite.".to_string(),
            "  alice uses sqlite. ".to_string(),
        ]);
        assert_eq!(
            ids,
            HashSet::from([EdgeType::deterministic_id("alice uses sqlite.")])
        );
    }

    #[test]
    fn stored_point_prefers_edge_text_and_falls_back() {
        let with_text = stored_edge_type_point("works_at", &props(Value::from(" Alice works ")));
        assert_eq!(with_text, Some(EdgeType::deterministic_id("Alice works")));

        let blank_text = stored_edge_type_point("works_at", &props(Value::from("   ")));
        assert_eq!(blank_text, Some(EdgeType::deterministic_id("works_at")));

        let no_text = stored_edge_type_point("works at", &HashMap::new());
        // `works at` and `works_at` normalise to one point.
        assert_eq!(no_text, Some(EdgeType::deterministic_id("works_at")));

        // A non-string edge_text is not a text: the relationship name decides.
        let number = stored_edge_type_point("knows", &props(Value::from(7)));
        assert_eq!(number, Some(EdgeType::deterministic_id("knows")));

        assert_eq!(stored_edge_type_point(" ", &props(Value::Null)), None);
    }

    #[test]
    fn stored_text_matches_the_stored_point() {
        for (name, properties) in [
            ("works_at", props(Value::from(" Alice works "))),
            ("works_at", props(Value::from("   "))),
            ("knows", props(Value::from(7))),
            (" ", props(Value::Null)),
        ] {
            let text = stored_edge_retrieval_text(name, &properties);
            assert_eq!(
                EdgeType::point_id_for(Some(&text), ""),
                stored_edge_type_point(name, &properties)
            );
        }
        assert_eq!(
            stored_edge_retrieval_text("works_at", &props(Value::from(" Alice works "))),
            "Alice works"
        );
    }

    #[test]
    fn points_in_use_keeps_only_wanted() {
        let a = EdgeType::deterministic_id("a");
        let b = EdgeType::deterministic_id("b");
        let c = EdgeType::deterministic_id("c");
        let wanted = HashSet::from([a, b]);
        let got = points_in_use(&wanted, [None, Some(c), Some(a), Some(a)]);
        assert_eq!(got, HashSet::from([a]));
    }
}
