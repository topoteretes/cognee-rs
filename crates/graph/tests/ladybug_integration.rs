#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code — panics are acceptable failures"
)]
//! Integration tests for `LadybugAdapter` using the shared GraphDBTrait test suite.
//!
//! These tests run against an embedded Ladybug database in a temporary directory
//! and require no external services.
#![cfg(feature = "ladybug")]

use crate::common;

use cognee_graph::{GraphDBTrait, LadybugAdapter};
use serial_test::serial;
use tempfile::TempDir;

/// Create a fresh Ladybug adapter backed by a temp directory.
async fn make_adapter() -> (LadybugAdapter, TempDir) {
    let dir = TempDir::new().expect("failed to create temp dir");
    let db_path = dir.path().join("test.db");
    let adapter = LadybugAdapter::new(db_path.to_str().unwrap())
        .await
        .expect("failed to create LadybugAdapter");
    adapter
        .initialize()
        .await
        .expect("failed to initialise Ladybug");
    (adapter, dir)
}

macro_rules! ladybug_test {
    ($name:ident) => {
        #[tokio::test]
        #[serial]
        async fn $name() {
            let (adapter, _dir) = make_adapter().await;
            common::$name(&adapter).await;
        }
    };
}

ladybug_test!(test_initialize_is_empty);
ladybug_test!(test_add_and_get_node);
ladybug_test!(test_add_nodes_batch);
ladybug_test!(test_has_node);
ladybug_test!(test_get_nodes_batch);
ladybug_test!(test_delete_node);
ladybug_test!(test_delete_nodes_batch);
ladybug_test!(test_node_upsert_same_id);
ladybug_test!(test_add_nodes_repeated_id_in_one_batch);
ladybug_test!(test_add_edges_repeated_key_in_one_batch);
ladybug_test!(test_add_and_has_edge);
ladybug_test!(test_add_edges_batch);
ladybug_test!(test_edge_upsert_same_key);
ladybug_test!(test_has_edges);
ladybug_test!(test_has_edges_batch_equivalence);
ladybug_test!(test_delete_edge_triples);
ladybug_test!(test_get_edges);
ladybug_test!(test_get_neighbors);
ladybug_test!(test_get_connections);
ladybug_test!(test_get_graph_data);
ladybug_test!(test_get_graph_data_surfaces_created_at);
ladybug_test!(test_get_graph_metrics);
ladybug_test!(test_get_filtered_graph_data);
ladybug_test!(test_get_candidate_nodes_by_label);
ladybug_test!(test_get_nodeset_subgraph_or);
ladybug_test!(test_get_nodeset_subgraph_and);
ladybug_test!(test_get_id_filtered_graph_data);
ladybug_test!(test_delete_graph);
ladybug_test!(test_node_delete_cascades_edges);
ladybug_test!(test_properties_json_round_trip);
ladybug_test!(test_get_neighborhood_depth1);
ladybug_test!(test_get_neighborhood_multiple_seeds);
ladybug_test!(test_get_neighborhood_empty_seeds);
ladybug_test!(test_get_neighborhood_scoped_cap_is_deterministic);
ladybug_test!(test_node_truth_state_round_trip);
ladybug_test!(test_node_truth_state_missing_and_invalid);
ladybug_test!(test_node_truth_state_preserves_other_properties);
ladybug_test!(test_update_node_property_preserves_edges_and_siblings);
ladybug_test!(test_replace_nodes_overwrites);
ladybug_test!(test_node_feedback_weight_round_trip);
ladybug_test!(test_node_feedback_weight_preserves_edges_and_siblings);
ladybug_test!(test_edge_feedback_weight_round_trip);
ladybug_test!(test_edge_feedback_weight_finds_unstamped_edges);
ladybug_test!(test_edge_feedback_weights_by_key);
ladybug_test!(test_learned_properties_survive_upsert);
ladybug_test!(test_property_writes_tolerate_nul_in_value);
ladybug_test!(test_edge_feedback_weight_rejects_non_finite);
ladybug_test!(test_nul_bytes_in_text_are_persistable);
ladybug_test!(test_get_timestamps_in_range_matches_default);
ladybug_test!(test_get_temporal_anchors_matches_default);
ladybug_test!(test_get_top_degree_node_ids_matches_default);
ladybug_test!(test_get_bounded_neighborhood_matches_default);
ladybug_test!(test_get_entity_type_names_matches_default);
ladybug_test!(test_entity_with_several_is_a_edges);
ladybug_test!(test_has_edges_matches_labels_exactly);
ladybug_test!(test_find_edge_type_points_in_use_matches_default);
ladybug_test!(test_find_edge_type_points_follows_edge_changes);
ladybug_test!(test_get_degree_one_nodes_matches_default);
ladybug_test!(test_get_incident_edges);
// The hub reads hybrid search bounds a hub with (SDK-2075).
ladybug_test!(test_count_relations_matches_default);
ladybug_test!(test_get_edges_between_matches_default);
ladybug_test!(test_get_neighborhood_by_edge_types_matches_default);

/// Timing of `get_degree_one_nodes` against the full-graph trait default on a
/// cognify-shaped graph (SDK-2018). Ignored: it prints the timings rather than
/// asserting them. Run with
/// `cargo test -p cognee-graph --features ladybug --test it_ladybug ladybug_integration::
/// degree_one_timing -- --ignored --nocapture`.
#[tokio::test]
#[serial]
#[ignore = "timing check: prints the timings, does not assert them"]
async fn degree_one_timing_on_a_large_graph() {
    use cognee_graph::EdgeData;
    use serde_json::json;
    use std::collections::HashMap;
    use std::time::Instant;

    const CHUNKS: usize = 2_000;
    const ENTITIES_PER_CHUNK: usize = 10;
    const TYPES: usize = 500;

    let (adapter, _dir) = make_adapter().await;
    let text = "lorem ipsum ".repeat(100);
    let mut nodes = Vec::new();
    let mut edges: Vec<EdgeData> = Vec::new();
    for t in 0..TYPES {
        nodes.push(
            json!({"id": format!("t{t}"), "name": format!("type {t}"), "type": "EntityType"}),
        );
    }
    for c in 0..CHUNKS {
        nodes.push(json!({
            "id": format!("c{c}"),
            "name": format!("chunk {c}"),
            "type": "DocumentChunk",
            "text": text,
        }));
        for e in 0..ENTITIES_PER_CHUNK {
            let id = format!("e{c}_{e}");
            nodes.push(json!({
                "id": id,
                "name": format!("entity {c} {e}"),
                "type": "Entity",
                "description": text,
            }));
            // The first entity of each chunk has lost its chunk edge: degree one.
            if e != 0 {
                edges.push((
                    format!("c{c}"),
                    id.clone(),
                    "contains".into(),
                    HashMap::new(),
                ));
            }
            let t = (c * ENTITIES_PER_CHUNK + e) % TYPES;
            edges.push((id, format!("t{t}"), "is_a".into(), HashMap::new()));
        }
    }
    let (node_count, edge_count) = (nodes.len(), edges.len());
    adapter.add_nodes_raw(nodes).await.unwrap();
    adapter.add_edges(&edges).await.unwrap();

    for node_type in ["Entity", "EntityType"] {
        let started = Instant::now();
        let native = adapter.get_degree_one_nodes(node_type).await.unwrap();
        let native_time = started.elapsed();
        let started = Instant::now();
        let default = cognee_graph::default_degree_one_nodes(&adapter, node_type)
            .await
            .unwrap();
        let default_time = started.elapsed();
        assert_eq!(native.len(), default.len(), "{node_type}");
        println!(
            "{node_type}: {} degree-one of {node_count} nodes / {edge_count} edges; \
             native {native_time:?}, default {default_time:?}",
            native.len()
        );
    }
}
