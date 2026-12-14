#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code — panics are acceptable failures"
)]
//! Structural edges (`is_part_of`, `contains`, `is_a`, ...) carried a nil
//! `data_id` in the ownership ledger, so a data-scoped delete never selected
//! them and the `EdgeType` points keyed on their retrieval text outlived the
//! item. (Since SDK-1694 O6 they carry their documents' ids instead, and the
//! delete selects them by triple.) These tests run the real cognify path and
//! the real delete service and assert on the points themselves.
//!
//! Cognify no longer writes `EdgeType` points (SDK-2041, Python SDK-1613), but
//! a store an earlier release wrote still holds them and the delete still
//! frees them. So each test seeds the points that release would have written
//! (one per retrieval text the ledger claims) after cognify, before the delete.
//!
//! The `EdgeType` id is many-to-one over edges, so the second half of the
//! contract matters as much as the first: a point a surviving item's edge
//! still needs must not go.
//!
//! Offline throughout — see `rollback_harness`.

use crate::rollback_harness;

use std::collections::BTreeSet;
use std::sync::Arc;

use cognee_database::DeleteDb;
use cognee_delete::{DeleteMode, DeleteRequest, DeleteScope, DeleteService};
use cognee_graph::GraphDBTrait;
use cognee_models::EdgeType;
use cognee_test_utils::MockLlm;
use cognee_vector::VectorDB;
use rollback_harness::{Harness, canned_graph_response, extraction_config};
use uuid::Uuid;

fn llm(files: usize) -> Arc<dyn cognee_llm::Llm> {
    Arc::new(MockLlm::new(vec![canned_graph_response(); files * 2 + 4]))
}

async fn delete_item(harness: &Harness, data_id: Uuid) {
    DeleteService::new(
        Arc::clone(&harness.storage),
        harness.db.clone() as Arc<dyn DeleteDb>,
    )
    .with_graph_db(Arc::clone(&harness.graph_db) as Arc<dyn GraphDBTrait>)
    .with_vector_db(Arc::clone(&harness.vector_db) as Arc<dyn VectorDB>)
    .execute(&DeleteRequest {
        scope: DeleteScope::DataInDataset {
            dataset_id: harness.dataset_id,
            data_id,
            delete_dataset_if_empty: false,
        },
        mode: DeleteMode::Soft,
        memory_only: false,
    })
    .await
    .expect("delete succeeds");
}

async fn edge_type_points(harness: &Harness) -> usize {
    harness
        .vector_db
        .collection_size("EdgeType", "relationship_name")
        .await
        .unwrap_or(0)
}

fn has_edge_type_point(harness: &Harness, text: &str) -> bool {
    harness
        .vector_db
        .get_payload(
            "EdgeType",
            "relationship_name",
            EdgeType::deterministic_id(text),
        )
        .is_some()
}

/// The distinct retrieval texts the ledger's edge rows still claim.
async fn claimed_texts(harness: &Harness) -> BTreeSet<String> {
    harness.claimed_edge_texts().await
}

/// After cognify: no edge point was written. Then seed the ones a release
/// before SDK-2041 wrote, for the delete to free.
async fn seed_after_cognify(harness: &Harness) {
    assert_eq!(edge_type_points(harness).await, 0, "edges are not embedded");
    harness
        .seed_legacy_edge_type_points(claimed_texts(harness).await)
        .await;
}

/// The regression: one item's structural `EdgeType` points are removed with it.
#[tokio::test]
async fn deleting_one_item_removes_its_structural_edge_type_points() {
    let mut harness = Harness::new().await;
    let data_id = harness.add_file("Alice works at Acme.").await;
    harness
        .run_over(&extraction_config(), &[data_id], llm(1))
        .await
        .expect("cognify succeeds");

    // Preconditions: the structural rows exist, carry the item's `data_id`
    // and no nil row beside them (SDK-1694 O6; a database written before
    // then holds the nil row, which `type_delete.rs` covers), and have their
    // points.
    let rows = harness.ledger_edges().await;
    assert!(
        rows.iter()
            .any(|row| row.relationship_name == "is_part_of" && row.data_id == data_id),
        "cognify records the structural is_part_of row for the item"
    );
    assert!(
        rows.iter().all(|row| !row.data_id.is_nil()),
        "and no nil row: {rows:?}"
    );
    seed_after_cognify(&harness).await;
    assert!(has_edge_type_point(&harness, "alice is a person."));
    assert!(has_edge_type_point(
        &harness,
        "Alice works at Acme. is part of rollback-0.txt."
    ));

    delete_item(&harness, data_id).await;

    assert_eq!(
        edge_type_points(&harness).await,
        0,
        "no EdgeType point outlives the only item that produced it"
    );
    assert!(
        harness.ledger_edges().await.is_empty(),
        "and no structural ledger row is left behind to claim a text"
    );
}

/// Two items share every structural text. Deleting one keeps exactly the
/// points the survivor's rows still claim; deleting the last removes them.
#[tokio::test]
async fn a_second_item_sharing_structural_edge_texts_keeps_its_points() {
    let mut harness = Harness::new().await;
    let first = harness.add_file("Alice works at Acme.").await;
    let second = harness.add_file("Alice also works at Acme.").await;
    harness
        .run_over(&extraction_config(), &[first, second], llm(2))
        .await
        .expect("cognify succeeds");
    seed_after_cognify(&harness).await;
    let before = edge_type_points(&harness).await;
    assert!(before > 0);

    delete_item(&harness, first).await;

    let claimed = claimed_texts(&harness).await;
    // `alice is a person.` is one text two items' rows share; the `is_part_of`
    // sentence names the file, so each item has its own.
    assert!(
        claimed.contains("alice is a person.")
            && claimed.contains("Document chunk mentions alice: A person.")
            && claimed.contains("Alice also works at Acme. is part of rollback-1.txt."),
        "the survivor's structural rows are still in the ledger: {claimed:?}"
    );
    assert!(
        !has_edge_type_point(&harness, "Alice works at Acme. is part of rollback-0.txt."),
        "the deleted item's own is_part_of point is gone"
    );
    for text in &claimed {
        assert!(
            has_edge_type_point(&harness, text),
            "the point for {text:?} is still claimed by the second item"
        );
    }
    assert_eq!(
        edge_type_points(&harness).await,
        claimed.len(),
        "and nothing the first item alone claimed is left over"
    );

    delete_item(&harness, second).await;

    assert_eq!(edge_type_points(&harness).await, 0);
    assert!(harness.ledger_edges().await.is_empty());
}
