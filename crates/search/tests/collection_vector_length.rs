#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code — panics are acceptable failures"
)]
//! A search whose query vector has another length than the collection's
//! stored vectors fails with the typed
//! [`SearchError::CollectionVectorLengthMismatch`] (Python's
//! `CollectionVectorLengthMismatchError`), not a stringified vector error —
//! for one search and, as in Python, for the whole search of several
//! datasets.
//!
//! Run with:
//!   cargo test --package cognee-search --test it collection_vector_length::

use std::sync::Arc;

use cognee_embedding::MockEmbeddingEngine;
use cognee_search::retrievers::ChunksRetriever;
use cognee_search::types::{SearchError, SearchRequest, SearchType};
use cognee_search::{SearchOrchestrator, SearchTypeRegistry};
use cognee_vector::{CollectionVectorLengthMismatch, MockVectorDB, VectorDB, VectorPoint};
use serde_json::json;
use uuid::Uuid;

/// A `DocumentChunk_text` collection of 3-number vectors, searched with an
/// embedding model of 2.
async fn orchestrator() -> SearchOrchestrator {
    let vector_db = MockVectorDB::new();
    vector_db
        .create_collection("DocumentChunk", "text", 3)
        .await
        .unwrap();
    vector_db
        .index_points(
            "DocumentChunk",
            "text",
            &[VectorPoint::new(Uuid::new_v4(), vec![1.0, 0.0, 0.0])
                .with_metadata("text", json!("a chunk"))],
        )
        .await
        .unwrap();
    let mut registry = SearchTypeRegistry::new();
    registry.register(Arc::new(ChunksRetriever::new(
        Arc::new(vector_db),
        Arc::new(MockEmbeddingEngine::new(2)),
        None,
    )));
    SearchOrchestrator::new(registry)
}

fn request() -> SearchRequest {
    let mut request: SearchRequest =
        serde_json::from_value(json!({"query_text": "a chunk?"})).expect("a minimal request");
    request.search_type = SearchType::Chunks;
    request
}

fn expected() -> CollectionVectorLengthMismatch {
    CollectionVectorLengthMismatch {
        collection: "DocumentChunk_text".to_string(),
        stored: 3,
        configured: 2,
    }
}

#[tokio::test]
async fn a_query_of_another_length_is_the_typed_mismatch() {
    match orchestrator().await.search(&request()).await {
        Err(SearchError::CollectionVectorLengthMismatch(mismatch)) => {
            assert_eq!(mismatch, expected())
        }
        other => panic!("expected CollectionVectorLengthMismatch, got {other:?}"),
    }
}

/// Decision 3 of SDK-2076: a mismatch on any dataset fails the whole search
/// of several datasets, as in Python, and keeps its type through the
/// fan-out.
#[tokio::test]
async fn a_mismatch_fails_the_whole_multi_dataset_search_typed() {
    let orchestrator = orchestrator().await.with_per_dataset_storage(true);
    let mut fanout = request();
    fanout.dataset_ids = Some(vec![Uuid::from_u128(0xa), Uuid::from_u128(0xb)]);

    match orchestrator.search_datasets(&fanout).await {
        Err(SearchError::CollectionVectorLengthMismatch(mismatch)) => {
            assert_eq!(mismatch, expected())
        }
        other => panic!("expected CollectionVectorLengthMismatch, got {other:?}"),
    }
    match orchestrator.search(&fanout).await {
        Err(SearchError::CollectionVectorLengthMismatch(mismatch)) => {
            assert_eq!(mismatch, expected())
        }
        other => panic!("expected CollectionVectorLengthMismatch, got {other:?}"),
    }
}
