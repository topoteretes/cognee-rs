#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code — panics are acceptable failures"
)]
//! The bounded graph-view reads against `MockGraphDB`, which inherits the
//! trait defaults: the shared contract cases then pin the default itself.
#![cfg(feature = "testing")]

#[allow(dead_code, reason = "only the bounded-read cases run against the mock")]
mod common;

use cognee_graph::MockGraphDB;

macro_rules! mock_test {
    ($name:ident) => {
        #[tokio::test]
        async fn $name() {
            let db = MockGraphDB::new();
            common::$name(&db).await;
        }
    };
}

mock_test!(test_get_top_degree_node_ids_matches_default);
mock_test!(test_get_bounded_neighborhood_matches_default);
mock_test!(test_get_entity_type_names_matches_default);
mock_test!(test_delete_edge_triples);
mock_test!(test_replace_nodes_overwrites);
// The edge feedback weights by `edge_object_id`: the trait's default lookup
// (a scan of `get_graph_data`) and its writes.
mock_test!(test_edge_feedback_weight_round_trip);
mock_test!(test_edge_feedback_weight_finds_unstamped_edges);
mock_test!(test_edge_feedback_weight_rejects_non_finite);
// The default keyed weight read (`get_edges` per source).
mock_test!(test_edge_feedback_weights_by_key);
// The mock's in-memory `find_edge_type_points_in_use` override against the
// trait default it stands in for.
mock_test!(test_find_edge_type_points_in_use_matches_default);
// Not `test_find_edge_type_points_follows_edge_changes`: the mock's `add_edges`
// appends instead of upserting by key, so its upsert step does not apply.
// The mock's in-memory `get_degree_one_nodes` override against the trait
// default it stands in for (SDK-2018).
mock_test!(test_get_degree_one_nodes_matches_default);
// The mock's batched `get_incident_edges` override.
mock_test!(test_get_incident_edges);
// The hub reads hybrid search bounds a hub with (SDK-2075).
mock_test!(test_count_relations_matches_default);
mock_test!(test_get_edges_between_matches_default);
mock_test!(test_get_neighborhood_by_edge_types_matches_default);
