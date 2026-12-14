//! The shared query-width contract case
//! ([`common::test_query_width_mismatch_is_refused`], SDK-2076) on the OSS
//! stores that have no shared-suite harness of their own: the `MockVectorDB`
//! test double, the per-dataset routing engine and (with the `lancedb`
//! feature) the LanceDB adapter. The brute-force and pgvector harnesses
//! register it next to their other shared cases.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "integration test — panics are acceptable"
)]

mod common;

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

#[cfg(all(feature = "lancedb", not(target_os = "android")))]
#[tokio::test]
async fn lancedb_query_width_mismatch_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let db = cognee_vector::LanceDbAdapter::new(dir.path().join("store.lance"))
        .await
        .unwrap();
    common::test_query_width_mismatch_is_refused(&db).await;
}
