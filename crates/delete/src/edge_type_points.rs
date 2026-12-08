//! Which `EdgeType_relationship_name` points a delete frees (SDK-709).
//!
//! An `EdgeType` point is keyed on an edge's retrieval text and shared by
//! every edge whose text normalises to the same id
//! ([`cognee_models::EdgeType::point_id_for`]). A delete may free the point of
//! a text the edges it removes carried only when
//!
//! 1. no surviving ledger row claims its text, and
//! 2. no edge left in the graph maps to that point id
//!    ([`GraphDBTrait::find_edge_type_points_in_use`]).
//!
//! The graph check compares **point ids**, so a surviving edge whose text is
//! "Alice uses SQLite." keeps the point of a removed "alice uses sqlite."
//! (SDK-2001). The ledger check is only partly on ids:
//!
//! - The run sweep reads every text claimed outside the run and compares
//!   point ids ([`unclaimed_points`]).
//! - The data and dataset deletes and the Hard node sweep ask the ledger for
//!   the candidate texts themselves: its SQL selects rows whose trimmed
//!   `relationship_name` or `edge_text` *equals* a candidate, so every claim
//!   it returns is a candidate verbatim, and hashing both sides afterwards
//!   only restates that exact match. A surviving row with a case or spacing
//!   variant of a candidate does not keep the point there; only check 2 does,
//!   and only while that row's edge is still in the graph. With no graph
//!   database (`graph_db = None`) check 2 is skipped and the SDK-2001
//!   behaviour remains on this path. Normalising that SQL prefilter is
//!   SDK-2001's own fix and is left to it.
//!
//! The edges a delete removes are the ones its ledger rows name and, when it
//! deletes graph nodes, every edge incident to them: those cascade with the
//! node whether or not a row names them (an ontology or legacy edge that
//! outlived its rows, the one edge of a degree-one node the Hard sweep
//! removes; SDK-1879). [`incident_edge_texts`] reads the second kind before
//! the nodes go, in one batched [`GraphDBTrait::get_incident_edges`] call.
//!
//! Python's provenance delete weighs only the edges its removed source ref
//! names (`_cleanup_orphaned_edge_types`), so an edge that cascades with an
//! endpoint leaves its point behind there. Rust is stricter.

use std::collections::BTreeSet;
use std::sync::Arc;

use cognee_graph::GraphDBTrait;
use cognee_models::EdgeType;
use cognee_vector::VectorDB;
use tracing::warn;
use uuid::Uuid;

use crate::{EDGE_TYPE_DATA_TYPE, EDGE_TYPE_FIELD, existing_vector_ids};

/// The distinct non-blank `EdgeType` retrieval texts of the stored edges
/// incident to `node_ids`: the edges a delete of those nodes takes with it.
/// Read before the delete, while the edges are still there.
///
/// Best-effort, like the rest of the `EdgeType` cleanup: a failed read is
/// returned as a warning with no texts, so the points of those edges are
/// kept rather than the delete failed.
pub(crate) async fn incident_edge_texts(
    graph_db: Option<&Arc<dyn GraphDBTrait>>,
    node_ids: &[String],
) -> (Vec<String>, Option<String>) {
    let Some(graph_db) = graph_db else {
        return (Vec::new(), None);
    };
    if node_ids.is_empty() {
        return (Vec::new(), None);
    }
    match graph_db.get_incident_edges(node_ids).await {
        Ok(edges) => {
            let texts: BTreeSet<String> = edges
                .iter()
                .map(|(_, _, relationship_name, properties)| {
                    cognee_graph::stored_edge_retrieval_text(relationship_name, properties)
                })
                .filter(|text| !text.is_empty())
                .collect();
            (texts.into_iter().collect(), None)
        }
        Err(error) => {
            let message = format!(
                "Failed to read the graph edges of {} deleted nodes: {error}; the EdgeType \
                 points of the edges that went with them were kept",
                node_ids.len()
            );
            warn!("{message}");
            (Vec::new(), Some(message))
        }
    }
}

/// The `EdgeType` point ids of `candidates` that no text in `claimed` maps
/// to. Compared on point ids, so a claim on any text that normalises to a
/// candidate's point keeps it. That matters only when `claimed` is not already
/// a subset of `candidates` (the run sweep's claims); the other callers' ledger
/// lookups match the candidate texts exactly (see the module doc).
pub(crate) fn unclaimed_points<S: AsRef<str>>(
    candidates: &[String],
    claimed: impl IntoIterator<Item = S>,
) -> BTreeSet<Uuid> {
    let claimed: BTreeSet<Uuid> = claimed
        .into_iter()
        .filter_map(|text| EdgeType::point_id_for(Some(text.as_ref()), ""))
        .collect();
    candidates
        .iter()
        .filter_map(|text| EdgeType::point_id_for(Some(text), ""))
        .filter(|point| !claimed.contains(point))
        .collect()
}

/// What [`points_no_edge_uses`] decided: the points a delete frees, whether
/// they are known to exist, and the warnings to report.
#[derive(Debug, Default)]
pub(crate) struct UnusedPoints {
    /// The points to free.
    pub(crate) ids: Vec<Uuid>,
    /// `true` when the existence probe answered, so every id is known to be
    /// stored. `false` when nothing was probed (no vector store, no graph to
    /// weigh against) or the probe failed: some ids may not exist.
    pub(crate) known_to_exist: bool,
    /// A failed probe or graph lookup, already logged.
    pub(crate) warnings: Vec<String>,
}

/// Of `points` (the unclaimed points of `candidates`), those that exist and
/// that no edge left in the graph maps to: what the delete frees. Called after
/// the graph delete, so the removed edges no longer count.
///
/// - Without a graph database nothing left the graph and nothing can be
///   asked: `points` is returned as the ledger decided it, unprobed.
/// - Only points that exist are weighed, and the graph is not asked at all
///   when none do (Python skips the lookup without the collection, as the
///   default lookup reads the whole graph). A failed probe is reported as a
///   warning and weighs every point against the graph instead, returned with
///   `known_to_exist: false`: returning them unweighed would let the Hard
///   sweep, which deletes without probing again, free a point a surviving
///   edge still uses, and counting them would report points that may never
///   have been stored.
/// - A failed graph lookup keeps every point and returns a warning, as
///   Python's cleanup does: a point kept is a leak the repair recovers
///   (`crates/delete/README.md`), a point freed too early breaks retrieval.
pub(crate) async fn points_no_edge_uses(
    graph_db: Option<&Arc<dyn GraphDBTrait>>,
    vector_db: Option<&Arc<dyn VectorDB>>,
    candidates: &[String],
    points: BTreeSet<Uuid>,
) -> UnusedPoints {
    let Some(graph_db) = graph_db else {
        return UnusedPoints {
            ids: points.into_iter().collect(),
            ..UnusedPoints::default()
        };
    };
    if points.is_empty() {
        return UnusedPoints {
            known_to_exist: true,
            ..UnusedPoints::default()
        };
    }
    let Some(vector_db) = vector_db else {
        return UnusedPoints {
            ids: points.into_iter().collect(),
            ..UnusedPoints::default()
        };
    };
    let mut warnings = Vec::new();
    let (points, known_to_exist) = match existing_vector_ids(
        vector_db,
        EDGE_TYPE_DATA_TYPE,
        EDGE_TYPE_FIELD,
        points.clone(),
    )
    .await
    {
        Ok(existing) => (existing.into_iter().collect::<BTreeSet<Uuid>>(), true),
        Err(error) => {
            let message = format!(
                "{error}; the {} candidate EdgeType points were weighed against the graph \
                 without knowing which exist",
                points.len()
            );
            warn!("{message}");
            warnings.push(message);
            (points, false)
        }
    };
    if points.is_empty() {
        return UnusedPoints {
            known_to_exist,
            warnings,
            ..UnusedPoints::default()
        };
    }
    let asked: Vec<String> = candidates
        .iter()
        .filter(|text| {
            EdgeType::point_id_for(Some(text), "").is_some_and(|point| points.contains(&point))
        })
        .cloned()
        .collect();
    match graph_db.find_edge_type_points_in_use(&asked).await {
        Ok(in_use) => UnusedPoints {
            ids: points
                .into_iter()
                .filter(|point| !in_use.contains(point))
                .collect(),
            known_to_exist,
            warnings,
        },
        Err(error) => {
            let message = format!(
                "Failed to check which EdgeType texts the graph still uses: {error}; {} \
                 EdgeType points were kept",
                points.len()
            );
            warn!("{message}");
            warnings.push(message);
            UnusedPoints {
                ids: Vec::new(),
                known_to_exist,
                warnings,
            }
        }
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

    fn strings(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| value.to_string()).collect()
    }

    /// A claim protects every candidate that shares its point id: case,
    /// spaces vs `_` and surrounding whitespace do not matter.
    #[test]
    fn unclaimed_points_compare_point_ids() {
        let candidates = strings(&["alice uses sqlite.", "works at", "likes", "  "]);
        let got = unclaimed_points(&candidates, ["Alice uses SQLite.", " works_at "]);
        assert_eq!(got, BTreeSet::from([EdgeType::deterministic_id("likes")]));
        assert_eq!(
            unclaimed_points(&candidates, Vec::<String>::new()).len(),
            3,
            "a blank candidate has no point"
        );
    }

    /// A failed existence probe still weighs every point against the graph:
    /// the point a surviving edge maps to is kept, the other one is freed.
    /// (The Hard sweep deletes what this returns without probing again.) The
    /// failure is reported, and the result is marked as not known to exist.
    #[tokio::test]
    async fn a_failed_probe_still_asks_the_graph() {
        let graph = cognee_graph::MockGraphDB::new();
        for id in ["a", "b"] {
            graph
                .add_node_raw(serde_json::json!({ "id": id, "name": id }))
                .await
                .unwrap();
        }
        graph.add_edge("a", "b", "Is A", None).await.unwrap();
        let graph: Arc<dyn GraphDBTrait> = Arc::new(graph);
        let vector =
            crate::tests::UnprobeableEdgeTypes(Arc::new(cognee_vector::MockVectorDB::new()));
        vector
            .create_collection(EDGE_TYPE_DATA_TYPE, EDGE_TYPE_FIELD, 3)
            .await
            .unwrap();
        let vector: Arc<dyn VectorDB> = Arc::new(vector);

        let candidates = strings(&["is_a", "likes"]);
        let points = unclaimed_points(&candidates, Vec::<String>::new());
        let unused = points_no_edge_uses(Some(&graph), Some(&vector), &candidates, points).await;

        assert_eq!(unused.ids, vec![EdgeType::deterministic_id("likes")]);
        assert!(!unused.known_to_exist, "the probe failed");
        assert_eq!(unused.warnings.len(), 1, "{:?}", unused.warnings);
        assert!(
            unused.warnings[0].contains("injected retrieve failure"),
            "{:?}",
            unused.warnings
        );
    }
}
