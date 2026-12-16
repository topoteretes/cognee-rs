//! The shared `score_by_ids_batch` contract case
//! ([`common::test_score_by_ids_batch`], SDK-2143) on the OSS stores that have
//! no shared-suite harness of their own: the `MockVectorDB` test double, the
//! per-dataset routing engine, an adapter that relies on the trait's default
//! (per-vector `score_by_ids`), and (with the `lancedb` feature) the LanceDB
//! adapter. The brute-force and pgvector harnesses register it next to their
//! other shared cases.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "integration test — panics are acceptable"
)]

use crate::common;

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use cognee_models::dataset_scope;
use cognee_test_utils::MockVectorDB;
use cognee_vector::{
    BruteForceVectorDB, DatasetRoutedVectorDB, DatasetVectorResolver, SearchResult, VectorDB,
    VectorDBResult, VectorPoint,
};
use uuid::Uuid;

#[tokio::test]
async fn mock_score_by_ids_batch() {
    common::test_score_by_ids_batch(&MockVectorDB::new()).await;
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

#[tokio::test]
async fn dataset_routed_score_by_ids_batch() {
    let routed = DatasetRoutedVectorDB::new(Arc::new(PerDataset::default()));
    dataset_scope::with_dataset(Uuid::new_v4(), common::test_score_by_ids_batch(&routed)).await;
}

/// A store that implements `score_by_ids` but not the batch, so the trait's
/// default answers it, and counts the per-vector calls that default makes.
#[derive(Default)]
struct PerVectorOnly {
    inner: BruteForceVectorDB,
    score_calls: AtomicUsize,
}

#[async_trait]
impl VectorDB for PerVectorOnly {
    async fn create_collection(&self, d: &str, f: &str, dim: usize) -> VectorDBResult<()> {
        self.inner.create_collection(d, f, dim).await
    }
    async fn has_collection(&self, d: &str, f: &str) -> VectorDBResult<bool> {
        self.inner.has_collection(d, f).await
    }
    async fn index_points(&self, d: &str, f: &str, points: &[VectorPoint]) -> VectorDBResult<()> {
        self.inner.index_points(d, f, points).await
    }
    async fn search_similar(
        &self,
        d: &str,
        f: &str,
        query_vector: &[f32],
        top_k: usize,
    ) -> VectorDBResult<Vec<SearchResult>> {
        self.inner.search_similar(d, f, query_vector, top_k).await
    }
    async fn delete_collection(&self, d: &str, f: &str) -> VectorDBResult<()> {
        self.inner.delete_collection(d, f).await
    }
    async fn retrieve(&self, d: &str, f: &str, ids: &[Uuid]) -> VectorDBResult<Vec<SearchResult>> {
        self.inner.retrieve(d, f, ids).await
    }
    async fn score_by_ids(
        &self,
        d: &str,
        f: &str,
        ids: &[Uuid],
        query_vector: &[f32],
    ) -> VectorDBResult<Option<Vec<SearchResult>>> {
        self.score_calls.fetch_add(1, Ordering::SeqCst);
        self.inner.score_by_ids(d, f, ids, query_vector).await
    }
    async fn collection_size(&self, d: &str, f: &str) -> VectorDBResult<usize> {
        self.inner.collection_size(d, f).await
    }
}

#[tokio::test]
async fn trait_default_score_by_ids_batch() {
    let db = PerVectorOnly::default();
    common::test_score_by_ids_batch(&db).await;

    // The default is one `score_by_ids` per vector.
    db.create_collection("Calls", "f", 2).await.unwrap();
    let before = db.score_calls.load(Ordering::SeqCst);
    let lists = db
        .score_by_ids_batch(
            "Calls",
            "f",
            &[Uuid::new_v4()],
            &[vec![1.0, 0.0], vec![0.0, 1.0], vec![1.0, 1.0]],
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(lists.len(), 3);
    assert_eq!(db.score_calls.load(Ordering::SeqCst) - before, 3);
}

/// An adapter without `score_by_ids` has no batch either: `Ok(None)`.
#[tokio::test]
async fn trait_default_is_none_without_score_by_ids() {
    struct NoScoring(BruteForceVectorDB);
    #[async_trait]
    impl VectorDB for NoScoring {
        async fn create_collection(&self, d: &str, f: &str, dim: usize) -> VectorDBResult<()> {
            self.0.create_collection(d, f, dim).await
        }
        async fn has_collection(&self, d: &str, f: &str) -> VectorDBResult<bool> {
            self.0.has_collection(d, f).await
        }
        async fn index_points(
            &self,
            d: &str,
            f: &str,
            points: &[VectorPoint],
        ) -> VectorDBResult<()> {
            self.0.index_points(d, f, points).await
        }
        async fn search_similar(
            &self,
            d: &str,
            f: &str,
            query_vector: &[f32],
            top_k: usize,
        ) -> VectorDBResult<Vec<SearchResult>> {
            self.0.search_similar(d, f, query_vector, top_k).await
        }
        async fn delete_collection(&self, d: &str, f: &str) -> VectorDBResult<()> {
            self.0.delete_collection(d, f).await
        }
        async fn retrieve(
            &self,
            d: &str,
            f: &str,
            ids: &[Uuid],
        ) -> VectorDBResult<Vec<SearchResult>> {
            self.0.retrieve(d, f, ids).await
        }
        async fn collection_size(&self, d: &str, f: &str) -> VectorDBResult<usize> {
            self.0.collection_size(d, f).await
        }
    }

    let db = NoScoring(BruteForceVectorDB::new());
    db.create_collection("None", "f", 2).await.unwrap();
    let scored = db
        .score_by_ids_batch("None", "f", &[Uuid::new_v4()], &[vec![1.0, 0.0]])
        .await
        .unwrap();
    assert!(scored.is_none(), "{scored:?}");
}

#[cfg(all(feature = "lancedb", not(target_os = "android")))]
#[tokio::test]
async fn lancedb_score_by_ids_batch() {
    let dir = tempfile::tempdir().unwrap();
    let db = cognee_vector::LanceDbAdapter::new(dir.path().join("store.lance"))
        .await
        .unwrap();
    common::test_score_by_ids_batch(&db).await;
}

#[cfg(all(feature = "lancedb", not(target_os = "android")))]
#[tokio::test]
async fn lancedb_score_by_ids() {
    let dir = tempfile::tempdir().unwrap();
    let db = cognee_vector::LanceDbAdapter::new(dir.path().join("store.lance"))
        .await
        .unwrap();
    common::test_score_by_ids(&db).await;
}
