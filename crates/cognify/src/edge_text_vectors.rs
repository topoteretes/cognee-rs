//! Dropping the legacy edge-text vector collection (SDK-2041).
//!
//! Earlier releases embedded the retrieval text of every graph edge into
//! `EdgeType_relationship_name`. Search now ranks an edge by the vectors of
//! the nodes it joins, so nothing reads or writes that collection any more,
//! and it is often the largest one of a dataset. Python cognee stopped writing
//! it in SDK-1613 and removes it with its `remove_edge_text_vectors`
//! migration; Rust has no migration runner for vector stores, so the drop runs
//! at the start of each cognify and code-graph run instead, against the
//! dataset's own vector store. Once the collection is gone the check costs one
//! `has_collection` call per run.
//!
//! There is no way back: the vectors could only be made again by embedding
//! every edge text, which nothing does any more.

use cognee_vector::VectorDB;
use tracing::{info, warn};

/// The data type of the legacy edge-text collection.
const EDGE_TEXT_DATA_TYPE: &str = "EdgeType";
/// The field of the legacy edge-text collection.
const EDGE_TEXT_FIELD: &str = "relationship_name";

/// The name of the collection [`drop_edge_text_vectors`] removes, as the
/// stores spell it (`{data_type}_{field}`).
pub const EDGE_TEXT_COLLECTION: &str = "EdgeType_relationship_name";

/// Remove the `EdgeType_relationship_name` collection from `vector_db`, if it
/// holds one.
///
/// Run inside the dataset's scope, so a dataset-routed store
/// (`ENABLE_BACKEND_ACCESS_CONTROL`) reaches that dataset's own engine. A
/// store without the collection is left alone.
///
/// Never fails. Python's migration passes over an adapter that cannot delete
/// a collection with a warning, because a leftover collection costs only its
/// size: nothing reads it. So any error here, from the existence check or the
/// delete, is logged and the run goes on; the next run tries again.
pub async fn drop_edge_text_vectors(vector_db: &dyn VectorDB) {
    match vector_db
        .has_collection(EDGE_TEXT_DATA_TYPE, EDGE_TEXT_FIELD)
        .await
    {
        Ok(false) => {}
        Ok(true) => match vector_db
            .delete_collection(EDGE_TEXT_DATA_TYPE, EDGE_TEXT_FIELD)
            .await
        {
            Ok(()) => info!(
                collection = EDGE_TEXT_COLLECTION,
                "Dropped the legacy edge-text vector collection: edges are no longer embedded"
            ),
            Err(error) => warn!(
                collection = EDGE_TEXT_COLLECTION,
                %error,
                "Could not drop the legacy edge-text vector collection; nothing reads or \
                 writes it any more, so it only costs its size and can be deleted by hand"
            ),
        },
        Err(error) => warn!(
            collection = EDGE_TEXT_COLLECTION,
            %error,
            "Could not check for the legacy edge-text vector collection; leaving it as it is"
        ),
    }
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code — panics are acceptable failures"
)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use async_trait::async_trait;
    use cognee_vector::{MockVectorDB, SearchResult, VectorDBError, VectorDBResult, VectorPoint};
    use uuid::Uuid;

    use super::*;

    #[tokio::test]
    async fn drops_the_collection_and_keeps_the_others() {
        let store = MockVectorDB::new();
        store
            .create_collection(EDGE_TEXT_DATA_TYPE, EDGE_TEXT_FIELD, 4)
            .await
            .unwrap();
        store.create_collection("Entity", "name", 4).await.unwrap();

        drop_edge_text_vectors(&store).await;

        assert!(
            !store
                .has_collection(EDGE_TEXT_DATA_TYPE, EDGE_TEXT_FIELD)
                .await
                .unwrap()
        );
        assert!(store.has_collection("Entity", "name").await.unwrap());
        // A second run finds nothing to do.
        drop_edge_text_vectors(&store).await;
    }

    /// A store whose calls fail: `has_collection` fails when `check_fails`,
    /// otherwise it reports the collection present and `delete_collection`
    /// fails. Counts the delete attempts.
    struct FailingStore {
        check_fails: bool,
        deletes: AtomicUsize,
    }

    #[async_trait]
    impl VectorDB for FailingStore {
        async fn create_collection(&self, _: &str, _: &str, _: usize) -> VectorDBResult<()> {
            Ok(())
        }
        async fn has_collection(&self, _: &str, _: &str) -> VectorDBResult<bool> {
            if self.check_fails {
                Err(VectorDBError::StorageError("store unreachable".into()))
            } else {
                Ok(true)
            }
        }
        async fn index_points(&self, _: &str, _: &str, _: &[VectorPoint]) -> VectorDBResult<()> {
            Ok(())
        }
        async fn search_similar(
            &self,
            _: &str,
            _: &str,
            _: &[f32],
            _: usize,
        ) -> VectorDBResult<Vec<SearchResult>> {
            Ok(vec![])
        }
        async fn delete_collection(&self, _: &str, _: &str) -> VectorDBResult<()> {
            self.deletes.fetch_add(1, Ordering::SeqCst);
            Err(VectorDBError::StorageError(
                "this adapter cannot drop a collection".into(),
            ))
        }
        async fn retrieve(
            &self,
            _: &str,
            _: &str,
            _: &[Uuid],
        ) -> VectorDBResult<Vec<SearchResult>> {
            Ok(vec![])
        }
        async fn collection_size(&self, _: &str, _: &str) -> VectorDBResult<usize> {
            Ok(0)
        }
    }

    /// A failing existence check or delete only warns: the call returns and
    /// the run it starts goes on.
    #[tokio::test]
    async fn a_failing_store_only_warns() {
        let unreachable = Arc::new(FailingStore {
            check_fails: true,
            deletes: AtomicUsize::new(0),
        });
        drop_edge_text_vectors(unreachable.as_ref()).await;
        assert_eq!(
            unreachable.deletes.load(Ordering::SeqCst),
            0,
            "no delete without a positive check"
        );

        let undeletable = Arc::new(FailingStore {
            check_fails: false,
            deletes: AtomicUsize::new(0),
        });
        drop_edge_text_vectors(undeletable.as_ref()).await;
        assert_eq!(undeletable.deletes.load(Ordering::SeqCst), 1);
    }
}
