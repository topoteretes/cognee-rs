//! The shared query- and write-width contract cases
//! ([`common::test_query_width_mismatch_is_refused`] and
//! [`common::test_write_width_mismatch_is_refused`], SDK-2076) on the OSS
//! stores that have no shared-suite harness of their own: the `MockVectorDB`
//! test double, the per-dataset routing engine and (with the `lancedb`
//! feature) the LanceDB adapter. The brute-force and pgvector harnesses
//! register them next to their other shared cases.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "integration test — panics are acceptable"
)]

use crate::common;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use cognee_models::dataset_scope;
use cognee_test_utils::MockVectorDB;
use cognee_vector::{
    BruteForceVectorDB, DatasetRoutedVectorDB, DatasetVectorResolver, VectorDB, VectorDBResult,
};
use uuid::Uuid;

#[tokio::test]
async fn mock_query_width_mismatch_is_refused() {
    common::test_query_width_mismatch_is_refused(&MockVectorDB::new()).await;
}

#[tokio::test]
async fn mock_write_width_mismatch_is_refused() {
    common::test_write_width_mismatch_is_refused(&MockVectorDB::new()).await;
}

/// One brute-force engine per dataset, provisioned on first use.
#[derive(Default)]
struct PerDataset {
    engines: Mutex<HashMap<Uuid, Arc<dyn VectorDB>>>,
}

#[async_trait]
impl DatasetVectorResolver for PerDataset {
    async fn vector_for_dataset(&self, dataset_id: Uuid) -> VectorDBResult<Arc<dyn VectorDB>> {
        // lock poison is unrecoverable
        let mut engines = self.engines.lock().unwrap();
        Ok(Arc::clone(engines.entry(dataset_id).or_insert_with(|| {
            Arc::new(BruteForceVectorDB::new()) as Arc<dyn VectorDB>
        })))
    }

    fn cached_vector(&self, dataset_id: Uuid) -> Option<Arc<dyn VectorDB>> {
        // lock poison is unrecoverable
        self.engines.lock().unwrap().get(&dataset_id).cloned()
    }

    fn cached_vectors(&self) -> Vec<Arc<dyn VectorDB>> {
        // lock poison is unrecoverable
        self.engines.lock().unwrap().values().cloned().collect()
    }
}

/// The routing engine forwards every search path, so a refusal from the
/// dataset's own engine must reach the caller unchanged.
#[tokio::test]
async fn dataset_routed_query_width_mismatch_is_refused() {
    let routed = DatasetRoutedVectorDB::new(Arc::new(PerDataset::default()));
    dataset_scope::with_dataset(
        Uuid::new_v4(),
        common::test_query_width_mismatch_is_refused(&routed),
    )
    .await;
}

#[tokio::test]
async fn dataset_routed_write_width_mismatch_is_refused() {
    let routed = DatasetRoutedVectorDB::new(Arc::new(PerDataset::default()));
    dataset_scope::with_dataset(
        Uuid::new_v4(),
        common::test_write_width_mismatch_is_refused(&routed),
    )
    .await;
}

#[cfg(all(feature = "lancedb", not(target_os = "android")))]
#[tokio::test]
async fn lancedb_query_width_mismatch_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let db = cognee_vector::LanceDbAdapter::new(dir.path().join("store.lance"))
        .await
        .unwrap();
    common::test_query_width_mismatch_is_refused(&db).await;
}

#[cfg(all(feature = "lancedb", not(target_os = "android")))]
#[tokio::test]
async fn lancedb_write_width_mismatch_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let db = cognee_vector::LanceDbAdapter::new(dir.path().join("store.lance"))
        .await
        .unwrap();
    common::test_write_width_mismatch_is_refused(&db).await;
}

/// A mixed `index_points` batch is a width refusal on LanceDB, as on pgvector
/// (the raw path's `validate_raw_vector_points` text is for
/// `upsert_raw_vectors` only).
#[cfg(all(feature = "lancedb", not(target_os = "android")))]
#[tokio::test]
async fn lancedb_dimension_validation() {
    let dir = tempfile::tempdir().unwrap();
    let db = cognee_vector::LanceDbAdapter::new(dir.path().join("store.lance"))
        .await
        .unwrap();
    common::test_dimension_validation(&db).await;
}

/// LanceDB judges a query by the width the open table stores now, not by its
/// cached width: a table dropped and re-created at another width by a writer
/// outside the adapter must not turn a valid query into a refusal.
///
/// The writer is a bare LanceDB connection: a second `LanceDbAdapter` on the
/// directory is refused (one live adapter per store, `StoreClaim`), so this is
/// the only way left for a table to change under the adapter's cache.
#[cfg(all(feature = "lancedb", not(target_os = "android")))]
#[tokio::test]
async fn lancedb_query_width_follows_a_table_recreated_elsewhere() {
    use std::sync::Arc as StdArc;

    use arrow_schema::{DataType, Field, Schema};
    use cognee_vector::{VectorDBError, VectorPoint};

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store.lance");
    let reader = cognee_vector::LanceDbAdapter::new(path.clone())
        .await
        .unwrap();
    assert!(
        cognee_vector::LanceDbAdapter::new(path.clone())
            .await
            .is_err(),
        "a second adapter on the directory is refused"
    );
    let id = Uuid::new_v4();

    reader.create_collection("Width", "f", 3).await.unwrap();
    reader
        .index_points("Width", "f", &[VectorPoint::new(id, vec![1.0, 0.0, 0.0])])
        .await
        .unwrap();
    reader
        .search_similar("Width", "f", &[1.0, 0.0, 0.0], 5)
        .await
        .unwrap();

    // The table re-created at width 4, behind the adapter's back.
    let writer = lancedb::connect(path.to_str().unwrap())
        .execute()
        .await
        .unwrap();
    writer.drop_table("Width_f", &[]).await.unwrap();
    let item = StdArc::new(Field::new("item", DataType::Float32, true));
    let schema = StdArc::new(Schema::new(vec![
        Field::new("id", DataType::FixedSizeBinary(16), false),
        Field::new("vector", DataType::FixedSizeList(item, 4), false),
        Field::new("metadata", DataType::Utf8, false),
    ]));
    writer
        .create_empty_table("Width_f", schema)
        .execute()
        .await
        .unwrap();

    let hits = reader
        .search_similar("Width", "f", &[0.0, 0.0, 0.0, 1.0], 5)
        .await
        .expect("the re-created table's width answers, not the cached one");
    assert!(hits.is_empty(), "the re-created table is empty");
    match reader
        .search_similar("Width", "f", &[1.0, 0.0, 0.0], 5)
        .await
    {
        Err(VectorDBError::DimensionMismatch {
            expected: 4,
            actual: 3,
            ..
        }) => {}
        other => panic!("expected DimensionMismatch {{ 4, 3 }}, got {other:?}"),
    }
}
