//! Pure-Rust in-memory brute-force `VectorDB` implementation.
//!
//! Linear-scan O(n) similarity search over all stored vectors. Used as:
//! - the Android default (LanceDB + Arrow do not cross-compile cleanly there);
//! - the `vector_db_url = ":memory:"` escape hatch on every target (handy
//!   for tests and ephemeral cognify runs);
//! - a test fixture in lieu of the testing-feature-gated `MockVectorDB`.
//!
//! **No persistence.** Data is lost on process restart. For durable storage
//! prefer the default `LanceDbAdapter` (on non-Android targets) or
//! `vector_db_provider="pgvector"`.
//!
//! **Memory:** O(n × dim). At ~6 GB for 1M × 1536-dim, this is a
//! soft cap — beyond that, pgvector is the correct choice.
//!
//! **Distance metric:** every collection scores by cosine distance
//! (`1 - cosine similarity`, lower = closer), returned ascending — the
//! `VectorDB` contract (see [`crate::SearchResult::distance`]). The
//! `VectorDB` trait's `create_collection(data_type, field_name, dimension)`
//! does not carry a `DistanceMetric`; per-collection metric plumbing is
//! beyond T5's scope.

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use tokio::sync::RwLock;
use uuid::Uuid;

use crate::collection_vector_length::raw_batch_width;
use crate::distance::{cmp_similarity_as_distance, cosine_similarity, score_points_by_ids};
use crate::error::{VectorDBError, VectorDBResult};
use crate::models::{SearchResult, VectorPoint};
use crate::node_filter::metadata_matches_node_filter;
use crate::vector_db_trait::VectorDB;
use crate::zero_norm::{warn_zero_norm_points, warn_zero_norm_query};

#[derive(Debug)]
struct Collection {
    dimension: usize,
    points: Vec<VectorPoint>,
}

/// In-memory brute-force vector database.
///
/// All collections are held in a single `tokio::sync::RwLock`. Cloning
/// the struct shares the same underlying storage (`Arc`-backed), so it
/// is safe to hand out to multiple async tasks.
#[derive(Debug, Clone, Default)]
pub struct BruteForceVectorDB {
    collections: Arc<RwLock<HashMap<String, Collection>>>,
}

impl BruteForceVectorDB {
    /// Construct an empty in-memory vector database.
    pub fn new() -> Self {
        Self {
            collections: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    /// Mirror `MockVectorDB::collection_key`: `"{data_type}_{field_name}"`.
    fn key(data_type: &str, field_name: &str) -> String {
        format!("{data_type}_{field_name}")
    }
}

#[async_trait]
impl VectorDB for BruteForceVectorDB {
    async fn create_collection(
        &self,
        data_type: &str,
        field_name: &str,
        dimension: usize,
    ) -> VectorDBResult<()> {
        let key = Self::key(data_type, field_name);
        let mut g = self.collections.write().await;
        if g.contains_key(&key) {
            return Err(VectorDBError::CollectionExists(key));
        }
        g.insert(
            key,
            Collection {
                dimension,
                points: Vec::new(),
            },
        );
        Ok(())
    }

    async fn has_collection(&self, data_type: &str, field_name: &str) -> VectorDBResult<bool> {
        let g = self.collections.read().await;
        Ok(g.contains_key(&Self::key(data_type, field_name)))
    }

    async fn index_points(
        &self,
        data_type: &str,
        field_name: &str,
        points: &[VectorPoint],
    ) -> VectorDBResult<()> {
        if points.is_empty() {
            return Ok(());
        }
        let key = Self::key(data_type, field_name);
        let mut g = self.collections.write().await;
        let coll = g
            .get_mut(&key)
            .ok_or_else(|| VectorDBError::CollectionNotFound(key.clone()))?;

        // Validate dimensions before mutating storage.
        for p in points {
            if p.vector.len() != coll.dimension {
                return Err(VectorDBError::DimensionMismatch {
                    collection: key.clone(),
                    expected: coll.dimension,
                    actual: p.vector.len(),
                });
            }
        }

        // Unlike LanceDB/pgvector this backend keeps the row — the denominator
        // has no direction, so it scores as orthogonal (distance 1.0): behind
        // every row with positive cosine similarity, ahead of rows pointing away
        // from the query. Degenerate either way, worth the same signal.
        warn_zero_norm_points("brute-force", &key, points);

        // Upsert by id: replace existing, otherwise append. On replace, union
        // dataset membership so a content-addressed point indexed under several
        // datasets stays retrievable for all of them (cross-dataset dedup).
        for p in points {
            if let Some(existing) = coll.points.iter_mut().find(|x| x.id == p.id) {
                let mut merged = p.clone();
                merged.merge_dataset_membership(existing);
                *existing = merged;
            } else {
                coll.points.push(p.clone());
            }
        }
        Ok(())
    }

    async fn upsert_raw_vectors(
        &self,
        data_type: &str,
        field_name: &str,
        points: &[VectorPoint],
    ) -> VectorDBResult<()> {
        // Empty input is a no-op — must not touch `points[0]`.
        if points.is_empty() {
            return Ok(());
        }
        let key = Self::key(data_type, field_name);
        // Raw upsert writes system-owned collections (TruthCentroid_vector and
        // friends); a zero-norm centroid stored here is unsearchable too.
        warn_zero_norm_points("brute-force", &key, points);
        let mut g = self.collections.write().await;

        // Self-create the collection when absent, sized from the longest
        // vector (nothing else ever creates a system-owned collection like
        // TruthCentroid_vector). `index_points` deliberately does NOT do this.
        // Every point is checked before any is stored, and before the
        // collection is created: a refused call leaves nothing behind.
        let dimension = raw_batch_width(&key, points, g.get(&key).map(|coll| coll.dimension))?;
        let coll = g.entry(key).or_insert_with(|| Collection {
            dimension,
            points: Vec::new(),
        });

        // Full-metadata by-id insert-or-replace — NO dataset-membership union
        // (that is index_points' job; raw upsert writes each point verbatim).
        for p in points {
            if let Some(existing) = coll.points.iter_mut().find(|x| x.id == p.id) {
                *existing = p.clone();
            } else {
                coll.points.push(p.clone());
            }
        }
        Ok(())
    }

    async fn search_similar(
        &self,
        data_type: &str,
        field_name: &str,
        query_vector: &[f32],
        top_k: usize,
    ) -> VectorDBResult<Vec<SearchResult>> {
        let key = Self::key(data_type, field_name);
        warn_zero_norm_query("brute-force", &key, query_vector);
        // Score under the read guard, then drop it before sorting + result
        // construction so we never hold the lock across the (synchronous,
        // but still post-await) sort/truncate step.
        let mut scored: Vec<(Uuid, f32, HashMap<String, serde_json::Value>)> = {
            let g = self.collections.read().await;
            let coll = g
                .get(&key)
                .ok_or_else(|| VectorDBError::CollectionNotFound(key.clone()))?;
            if query_vector.len() != coll.dimension {
                return Err(VectorDBError::DimensionMismatch {
                    collection: key.clone(),
                    expected: coll.dimension,
                    actual: query_vector.len(),
                });
            }
            coll.points
                .iter()
                .map(|p| {
                    (
                        p.id,
                        cosine_similarity(&p.vector, query_vector),
                        p.metadata.clone(),
                    )
                })
                .collect()
        };

        // Closest first (ascending distance), NaN last — ranked at the
        // similarity's precision, reported as the distance `1 - s`.
        scored.sort_by(|a, b| cmp_similarity_as_distance(a.1, b.1));
        scored.truncate(top_k);
        Ok(scored
            .into_iter()
            .map(|(id, similarity, metadata)| SearchResult {
                id,
                distance: 1.0 - similarity,
                metadata,
            })
            .collect())
    }

    /// Exact server-side node-set filter: drop out-of-set points during the
    /// scan, *before* ranking + `top_k` truncation (filter-then-limit), so an
    /// in-set point is never crowded out by higher-similarity out-of-set points
    /// regardless of collection size (finding F9). With no filter this is
    /// identical to [`search_similar`](Self::search_similar).
    async fn search_similar_filtered(
        &self,
        data_type: &str,
        field_name: &str,
        query_vector: &[f32],
        top_k: usize,
        node_name: Option<&[String]>,
        node_name_filter_operator: &str,
    ) -> VectorDBResult<Vec<SearchResult>> {
        let requested: Option<&[String]> = match node_name {
            Some(names) if !names.is_empty() => Some(names),
            _ => None,
        };
        let key = Self::key(data_type, field_name);
        warn_zero_norm_query("brute-force", &key, query_vector);
        // Score (and filter) under the read guard, then drop it before the
        // sort/truncate, mirroring `search_similar`.
        let mut scored: Vec<(Uuid, f32, HashMap<String, serde_json::Value>)> = {
            let g = self.collections.read().await;
            let coll = g
                .get(&key)
                .ok_or_else(|| VectorDBError::CollectionNotFound(key.clone()))?;
            if query_vector.len() != coll.dimension {
                return Err(VectorDBError::DimensionMismatch {
                    collection: key.clone(),
                    expected: coll.dimension,
                    actual: query_vector.len(),
                });
            }
            coll.points
                .iter()
                .filter(|p| match requested {
                    Some(names) => metadata_matches_node_filter(
                        &p.metadata,
                        Some(names),
                        node_name_filter_operator,
                    ),
                    None => true,
                })
                .map(|p| {
                    (
                        p.id,
                        cosine_similarity(&p.vector, query_vector),
                        p.metadata.clone(),
                    )
                })
                .collect()
        };

        scored.sort_by(|a, b| cmp_similarity_as_distance(a.1, b.1));
        scored.truncate(top_k);
        Ok(scored
            .into_iter()
            .map(|(id, similarity, metadata)| SearchResult {
                id,
                distance: 1.0 - similarity,
                metadata,
            })
            .collect())
    }

    async fn retrieve(
        &self,
        data_type: &str,
        field_name: &str,
        ids: &[Uuid],
    ) -> VectorDBResult<Vec<SearchResult>> {
        // Empty input short-circuits before taking the lock (mirrors
        // index_points's empty-input guard).
        if ids.is_empty() {
            return Ok(vec![]);
        }
        let key = Self::key(data_type, field_name);
        let g = self.collections.read().await;
        // Deliberate divergence from the CollectionNotFound idiom used
        // elsewhere in this file: a missing collection yields an empty result
        // (Python-parity — see the trait doc-comment on `retrieve`).
        let Some(coll) = g.get(&key) else {
            return Ok(vec![]);
        };
        Ok(coll
            .points
            .iter()
            .filter(|p| ids.contains(&p.id))
            .map(|p| SearchResult {
                id: p.id,
                distance: 0.0,
                metadata: p.metadata.clone(),
            })
            .collect())
    }

    async fn score_by_ids(
        &self,
        data_type: &str,
        field_name: &str,
        ids: &[Uuid],
        query_vector: &[f32],
    ) -> VectorDBResult<Option<Vec<SearchResult>>> {
        if ids.is_empty() {
            return Ok(Some(vec![]));
        }
        let key = Self::key(data_type, field_name);
        let g = self.collections.read().await;
        let Some(coll) = g.get(&key) else {
            return Ok(Some(vec![]));
        };
        if query_vector.len() != coll.dimension {
            return Err(VectorDBError::DimensionMismatch {
                collection: key,
                expected: coll.dimension,
                actual: query_vector.len(),
            });
        }
        Ok(Some(
            score_points_by_ids(&coll.points, ids, &[query_vector])
                .pop()
                .unwrap_or_default(),
        ))
    }

    /// One pass over the collection for the whole batch, scored by the same
    /// helper as [`score_by_ids`](VectorDB::score_by_ids).
    async fn score_by_ids_batch(
        &self,
        data_type: &str,
        field_name: &str,
        ids: &[Uuid],
        query_vectors: &[Vec<f32>],
    ) -> VectorDBResult<Option<Vec<Vec<SearchResult>>>> {
        if ids.is_empty() || query_vectors.is_empty() {
            return Ok(Some(vec![Vec::new(); query_vectors.len()]));
        }
        let key = Self::key(data_type, field_name);
        let g = self.collections.read().await;
        let Some(coll) = g.get(&key) else {
            return Ok(Some(vec![Vec::new(); query_vectors.len()]));
        };
        if let Some(query_vector) = query_vectors.iter().find(|q| q.len() != coll.dimension) {
            return Err(VectorDBError::DimensionMismatch {
                collection: key,
                expected: coll.dimension,
                actual: query_vector.len(),
            });
        }
        Ok(Some(score_points_by_ids(&coll.points, ids, query_vectors)))
    }

    async fn delete_collection(&self, data_type: &str, field_name: &str) -> VectorDBResult<()> {
        let mut g = self.collections.write().await;
        g.remove(&Self::key(data_type, field_name));
        Ok(())
    }

    async fn delete_points(
        &self,
        data_type: &str,
        field_name: &str,
        point_ids: &[Uuid],
    ) -> VectorDBResult<()> {
        let key = Self::key(data_type, field_name);
        let mut g = self.collections.write().await;
        let coll = g
            .get_mut(&key)
            .ok_or_else(|| VectorDBError::CollectionNotFound(key.clone()))?;
        coll.points.retain(|p| !point_ids.contains(&p.id));
        Ok(())
    }

    async fn collection_size(&self, data_type: &str, field_name: &str) -> VectorDBResult<usize> {
        let key = Self::key(data_type, field_name);
        let g = self.collections.read().await;
        let coll = g
            .get(&key)
            .ok_or_else(|| VectorDBError::CollectionNotFound(key.clone()))?;
        Ok(coll.points.len())
    }

    async fn list_collections(&self) -> VectorDBResult<Vec<(String, String)>> {
        let g = self.collections.read().await;
        let mut out: Vec<(String, String)> = g
            .keys()
            .filter_map(|k| {
                k.split_once('_')
                    .map(|(a, b)| (a.to_string(), b.to_string()))
            })
            .collect();
        out.sort();
        Ok(out)
    }

    async fn list_point_ids(&self, data_type: &str, field_name: &str) -> VectorDBResult<Vec<Uuid>> {
        let key = Self::key(data_type, field_name);
        let g = self.collections.read().await;
        Ok(g.get(&key)
            .map(|coll| coll.points.iter().map(|p| p.id).collect())
            .unwrap_or_default())
    }

    async fn retrieve_points(
        &self,
        data_type: &str,
        field_name: &str,
        ids: &[Uuid],
    ) -> VectorDBResult<Vec<VectorPoint>> {
        if ids.is_empty() {
            return Ok(vec![]);
        }
        let key = Self::key(data_type, field_name);
        let g = self.collections.read().await;
        Ok(g.get(&key)
            .map(|coll| {
                coll.points
                    .iter()
                    .filter(|p| ids.contains(&p.id))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default())
    }
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code — panics are acceptable"
)]
mod tests {
    use super::*;
    use std::collections::HashMap as Hm;
    use uuid::Uuid;

    fn point(id_seed: u128, v: Vec<f32>) -> VectorPoint {
        VectorPoint {
            id: Uuid::from_u128(id_seed),
            vector: v,
            metadata: Hm::new(),
        }
    }

    #[tokio::test]
    async fn create_then_has_collection() {
        let db = BruteForceVectorDB::new();
        assert!(!db.has_collection("T", "f").await.unwrap());
        db.create_collection("T", "f", 4).await.unwrap();
        assert!(db.has_collection("T", "f").await.unwrap());
    }

    #[tokio::test]
    async fn create_duplicate_returns_exists() {
        let db = BruteForceVectorDB::new();
        db.create_collection("T", "f", 4).await.unwrap();
        let err = db.create_collection("T", "f", 4).await.unwrap_err();
        assert!(
            matches!(err, VectorDBError::CollectionExists(ref k) if k == "T_f"),
            "expected CollectionExists, got {err:?}",
        );
    }

    #[tokio::test]
    async fn index_dim_mismatch_returns_error() {
        let db = BruteForceVectorDB::new();
        db.create_collection("T", "f", 3).await.unwrap();
        let p = point(1, vec![1.0, 2.0]); // dim 2, expected 3
        let err = db.index_points("T", "f", &[p]).await.unwrap_err();
        assert!(
            matches!(
                err,
                VectorDBError::DimensionMismatch {
                    expected: 3,
                    actual: 2,
                    ..
                }
            ),
            "expected DimensionMismatch 3 vs 2, got {err:?}",
        );
    }

    #[tokio::test]
    async fn index_replaces_by_id() {
        let db = BruteForceVectorDB::new();
        db.create_collection("T", "f", 2).await.unwrap();
        let p_v1 = point(1, vec![1.0, 0.0]);
        let p_v2 = point(1, vec![0.0, 1.0]); // same id, new vector
        db.index_points("T", "f", &[p_v1]).await.unwrap();
        db.index_points("T", "f", &[p_v2]).await.unwrap();
        assert_eq!(db.collection_size("T", "f").await.unwrap(), 1);

        // Query for [0,1] → the upserted vector should be at distance 0.0.
        let results = db.search_similar("T", "f", &[0.0, 1.0], 1).await.unwrap();
        assert_eq!(results.len(), 1);
        assert!(
            results[0].distance.abs() < 1e-5,
            "upserted vector should be at distance 0.0, got {}",
            results[0].distance
        );
    }

    #[tokio::test]
    async fn search_ranks_by_ascending_distance() {
        let db = BruteForceVectorDB::new();
        db.create_collection("T", "f", 3).await.unwrap();
        let a = point(1, vec![1.0, 0.0, 0.0]);
        let b = point(2, vec![0.0, 1.0, 0.0]);
        let c = point(3, vec![0.0, 0.0, 1.0]);
        db.index_points("T", "f", &[a, b, c]).await.unwrap();

        let results = db
            .search_similar("T", "f", &[1.0, 0.0, 0.0], 3)
            .await
            .unwrap();
        assert_eq!(results.len(), 3);
        assert_eq!(results[0].id, Uuid::from_u128(1), "A should rank first");
        // Tail order is implementation-defined for ties (both 1.0); just
        // assert ascending and that A wins.
        assert!(results[0].distance <= results[1].distance);
        assert!(results[1].distance <= results[2].distance);
        assert!(
            results[0].distance.abs() < 1e-5,
            "self-distance should be ~0.0, got {}",
            results[0].distance
        );
        assert!((results[1].distance - 1.0).abs() < 1e-5);
    }

    #[tokio::test]
    async fn search_empty_collection_returns_empty() {
        let db = BruteForceVectorDB::new();
        db.create_collection("T", "f", 3).await.unwrap();
        let results = db
            .search_similar("T", "f", &[1.0, 0.0, 0.0], 5)
            .await
            .unwrap();
        assert!(results.is_empty());
    }

    #[tokio::test]
    async fn search_query_dim_mismatch_returns_error() {
        let db = BruteForceVectorDB::new();
        db.create_collection("T", "f", 3).await.unwrap();
        let err = db
            .search_similar("T", "f", &[1.0, 0.0], 5)
            .await
            .unwrap_err();
        assert!(
            matches!(
                err,
                VectorDBError::DimensionMismatch {
                    expected: 3,
                    actual: 2,
                    ..
                }
            ),
            "expected DimensionMismatch, got {err:?}",
        );
    }

    #[tokio::test]
    async fn delete_points_removes_matching_ids() {
        let db = BruteForceVectorDB::new();
        db.create_collection("T", "f", 2).await.unwrap();
        let a = point(1, vec![1.0, 0.0]);
        let b = point(2, vec![0.0, 1.0]);
        let c = point(3, vec![1.0, 1.0]);
        db.index_points("T", "f", &[a, b, c]).await.unwrap();
        db.delete_points("T", "f", &[Uuid::from_u128(1), Uuid::from_u128(3)])
            .await
            .unwrap();
        assert_eq!(db.collection_size("T", "f").await.unwrap(), 1);
    }

    #[tokio::test]
    async fn delete_collection_is_idempotent() {
        let db = BruteForceVectorDB::new();
        db.create_collection("T", "f", 2).await.unwrap();
        db.delete_collection("T", "f").await.unwrap();
        // Deleting again should not error.
        db.delete_collection("T", "f").await.unwrap();
        assert!(!db.has_collection("T", "f").await.unwrap());
    }

    #[tokio::test]
    async fn list_collections_returns_pairs() {
        let db = BruteForceVectorDB::new();
        let empty = db.list_collections().await.unwrap();
        assert!(empty.is_empty());

        db.create_collection("DocumentChunk", "text", 3)
            .await
            .unwrap();
        db.create_collection("Entity", "name", 3).await.unwrap();

        let pairs = db.list_collections().await.unwrap();
        assert_eq!(pairs.len(), 2);
        assert!(pairs.contains(&("DocumentChunk".to_string(), "text".to_string())));
        assert!(pairs.contains(&("Entity".to_string(), "name".to_string())));
    }

    #[tokio::test]
    async fn collection_size_after_upsert() {
        let db = BruteForceVectorDB::new();
        db.create_collection("T", "f", 2).await.unwrap();
        assert_eq!(db.collection_size("T", "f").await.unwrap(), 0);
        db.index_points(
            "T",
            "f",
            &[point(1, vec![1.0, 0.0]), point(2, vec![0.0, 1.0])],
        )
        .await
        .unwrap();
        assert_eq!(db.collection_size("T", "f").await.unwrap(), 2);
        // Re-upsert same id 1; size stays 2.
        db.index_points("T", "f", &[point(1, vec![0.5, 0.5])])
            .await
            .unwrap();
        assert_eq!(db.collection_size("T", "f").await.unwrap(), 2);
    }

    #[tokio::test]
    async fn retrieve_returns_matching_points_only() {
        let db = BruteForceVectorDB::new();
        db.create_collection("T", "f", 2).await.unwrap();
        let mut p1 = point(1, vec![1.0, 0.0]);
        p1.metadata.insert("k".to_string(), serde_json::json!("v1"));
        let p2 = point(2, vec![0.0, 1.0]);
        let p3 = point(3, vec![1.0, 1.0]);
        db.index_points("T", "f", &[p1, p2, p3]).await.unwrap();

        let unknown = Uuid::from_u128(999);
        let results = db
            .retrieve("T", "f", &[Uuid::from_u128(1), Uuid::from_u128(2), unknown])
            .await
            .unwrap();

        // Exactly the two known ids, order-independent.
        let ids: std::collections::HashSet<Uuid> = results.iter().map(|r| r.id).collect();
        assert_eq!(
            ids,
            [Uuid::from_u128(1), Uuid::from_u128(2)]
                .into_iter()
                .collect()
        );
        for r in &results {
            assert_eq!(r.distance, 0.0, "retrieve always sets distance to 0.0");
        }
        // Metadata is returned verbatim.
        let r1 = results.iter().find(|r| r.id == Uuid::from_u128(1)).unwrap();
        assert_eq!(r1.metadata.get("k"), Some(&serde_json::json!("v1")));
    }

    #[tokio::test]
    async fn list_point_ids_and_retrieve_points_read_the_stored_rows() {
        let db = BruteForceVectorDB::new();
        assert!(db.list_point_ids("T", "f").await.unwrap().is_empty());
        assert!(
            db.retrieve_points("T", "f", &[Uuid::from_u128(1)])
                .await
                .unwrap()
                .is_empty()
        );
        db.create_collection("T", "f", 2).await.unwrap();
        db.index_points(
            "T",
            "f",
            &[point(1, vec![1.0, 0.0]), point(2, vec![0.0, 1.0])],
        )
        .await
        .unwrap();
        let mut ids = db.list_point_ids("T", "f").await.unwrap();
        ids.sort();
        assert_eq!(ids, vec![Uuid::from_u128(1), Uuid::from_u128(2)]);
        let points = db
            .retrieve_points("T", "f", &[Uuid::from_u128(2), Uuid::from_u128(9)])
            .await
            .unwrap();
        assert_eq!(points.len(), 1);
        assert_eq!(points[0].vector, vec![0.0, 1.0]);
    }

    #[tokio::test]
    async fn retrieve_missing_collection_returns_empty() {
        let db = BruteForceVectorDB::new();
        // Never created — must be Ok([]), not Err(CollectionNotFound).
        let results = db
            .retrieve("Nope", "field", &[Uuid::from_u128(1)])
            .await
            .unwrap();
        assert!(results.is_empty());
    }

    #[tokio::test]
    async fn retrieve_empty_ids_returns_empty() {
        let db = BruteForceVectorDB::new();
        db.create_collection("T", "f", 2).await.unwrap();
        db.index_points("T", "f", &[point(1, vec![1.0, 0.0])])
            .await
            .unwrap();
        let results = db.retrieve("T", "f", &[]).await.unwrap();
        assert!(results.is_empty());
    }

    #[tokio::test]
    async fn collection_size_unknown_collection_errors() {
        let db = BruteForceVectorDB::new();
        let err = db.collection_size("T", "f").await.unwrap_err();
        assert!(
            matches!(err, VectorDBError::CollectionNotFound(_)),
            "expected CollectionNotFound, got {err:?}",
        );
    }
}
