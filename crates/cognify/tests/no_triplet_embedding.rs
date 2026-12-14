#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code — panics are acceptable failures"
)]
//! Cognify writes no `Triplet_text` collection (SDK-1039, Python SDK-1115)
//! and no `EdgeType_relationship_name` collection (SDK-2041, Python
//! SDK-1613), and drops the latter from a store an earlier release left it in.
//!
//! Python stopped embedding triplets, then edge texts, at cognify time; Rust
//! follows with no opt-in. The graph still gets its edges, so the assertions
//! are not vacuous.
//!
//! Offline throughout — see `rollback_harness`.

use crate::rollback_harness;

use std::sync::Arc;

use cognee_test_utils::MockLlm;
use cognee_vector::VectorDB;
use rollback_harness::{Harness, canned_graph_response, extraction_config};

/// The edge-text collections a run must leave absent: Python's
/// `assert_no_edge_text_vectors`, plus the older `Triplet_text`.
async fn assert_no_edge_text_vectors(harness: &Harness) {
    for (data_type, field) in [("EdgeType", "relationship_name"), ("Triplet", "text")] {
        assert!(
            !harness
                .vector_db
                .has_collection(data_type, field)
                .await
                .expect("collection lookup"),
            "cognify must leave no {data_type}_{field} collection"
        );
    }
}

#[tokio::test]
async fn cognify_writes_no_edge_text_collection() {
    let mut harness = Harness::new().await;
    let file = harness.add_file("Alice works at Acme.").await;

    let result = harness
        .run_over(
            &extraction_config(),
            &[file],
            Arc::new(MockLlm::new(vec![canned_graph_response(); 6])),
        )
        .await
        .expect("cognify completes");

    assert!(
        !result.edges.is_empty(),
        "the fixture must yield edges, or the assertions below prove nothing"
    );
    assert_no_edge_text_vectors(&harness).await;
}

/// A store an earlier release wrote still holds `EdgeType_relationship_name`:
/// the next cognify drops it before it writes anything, as Python's
/// `remove_edge_text_vectors` migration does, and the run itself completes.
#[tokio::test]
async fn cognify_drops_a_legacy_edge_text_collection() {
    let mut harness = Harness::new().await;
    harness
        .vector_db
        .create_collection("EdgeType", "relationship_name", 8)
        .await
        .expect("seed the legacy collection");
    let file = harness.add_file("Alice works at Acme.").await;

    let result = harness
        .run_over(
            &extraction_config(),
            &[file],
            Arc::new(MockLlm::new(vec![canned_graph_response(); 6])),
        )
        .await
        .expect("cognify completes");

    assert!(!result.edges.is_empty());
    assert_no_edge_text_vectors(&harness).await;
}
