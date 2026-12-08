//! [`FailingDeleteDb`]: a [`DeleteDb`] wrapper whose `delete_dataset` fails
//! for one dataset id — drives the "stop at the first failing dataset"
//! (`DeleteError::Partial`) paths of the per-dataset deletes — and, with
//! [`FailingDeleteDb::with_failing_delete_data`], whose `delete_data` fails
//! for one data id. With [`FailingDeleteDb::with_failing_tenant_lookup`],
//! `get_dataset_by_id` fails once a delete has selected its edge rows: the
//! lookup of the ledger tenants (SDK-1565 S4).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;
use cognee_database::{ClaimantScope, DatabaseError, DeleteDb, GraphEdge, GraphNode};
use cognee_models::{Data, Dataset};
use uuid::Uuid;

/// Forwards every [`DeleteDb`] call to `inner`, except that
/// `delete_dataset(fail_delete_of)` and `delete_data(fail_delete_data_of)`
/// return a `QueryError`.
pub struct FailingDeleteDb {
    inner: Arc<dyn DeleteDb>,
    fail_delete_of: Option<Uuid>,
    fail_delete_data_of: Option<Uuid>,
    fail_tenant_lookup: bool,
    edges_selected: AtomicBool,
}

impl FailingDeleteDb {
    /// Wrap `inner`; `delete_dataset` fails for `fail_delete_of` (never when
    /// `None`).
    pub fn new(inner: Arc<dyn DeleteDb>, fail_delete_of: Option<Uuid>) -> Self {
        Self {
            inner,
            fail_delete_of,
            fail_delete_data_of: None,
            fail_tenant_lookup: false,
            edges_selected: AtomicBool::new(false),
        }
    }

    /// Also fail `get_dataset_by_id` once `get_unique_edges_for_data` or
    /// `get_unique_edges_for_datasets` has been called: the delete has
    /// resolved its targets and selected its rows, and now looks up the
    /// ledger tenants of their datasets.
    #[must_use]
    pub fn with_failing_tenant_lookup(mut self) -> Self {
        self.fail_tenant_lookup = true;
        self
    }

    fn mark_edges_selected(&self) {
        self.edges_selected.store(true, Ordering::SeqCst);
    }

    /// Also fail `delete_data` for `data_id`.
    #[must_use]
    pub fn with_failing_delete_data(mut self, data_id: Uuid) -> Self {
        self.fail_delete_data_of = Some(data_id);
        self
    }
}

#[async_trait]
impl DeleteDb for FailingDeleteDb {
    async fn get_data(&self, id: Uuid) -> Result<Option<Data>, DatabaseError> {
        DeleteDb::get_data(self.inner.as_ref(), id).await
    }

    async fn resolve_data_id(
        &self,
        dataset_id: Uuid,
        data_id: Uuid,
    ) -> Result<Option<Uuid>, DatabaseError> {
        DeleteDb::resolve_data_id(self.inner.as_ref(), dataset_id, data_id).await
    }

    async fn delete_data(&self, id: Uuid) -> Result<(), DatabaseError> {
        if Some(id) == self.fail_delete_data_of {
            return Err(DatabaseError::QueryError(
                "simulated delete_data failure".into(),
            ));
        }
        DeleteDb::delete_data(self.inner.as_ref(), id).await
    }

    async fn delete_edge_evidence(
        &self,
        dataset_id: Uuid,
        data_id: Option<Uuid>,
    ) -> Result<u64, DatabaseError> {
        DeleteDb::delete_edge_evidence(self.inner.as_ref(), dataset_id, data_id).await
    }

    async fn count_data_dataset_links(&self, data_id: Uuid) -> Result<usize, DatabaseError> {
        DeleteDb::count_data_dataset_links(self.inner.as_ref(), data_id).await
    }

    async fn list_datasets_for_data(&self, data_id: Uuid) -> Result<Vec<Dataset>, DatabaseError> {
        DeleteDb::list_datasets_for_data(self.inner.as_ref(), data_id).await
    }

    async fn count_data_location_references(&self, location: &str) -> Result<usize, DatabaseError> {
        DeleteDb::count_data_location_references(self.inner.as_ref(), location).await
    }

    async fn get_dataset_data(&self, dataset_id: Uuid) -> Result<Vec<Data>, DatabaseError> {
        DeleteDb::get_dataset_data(self.inner.as_ref(), dataset_id).await
    }

    async fn count_dataset_data(&self, dataset_id: Uuid) -> Result<usize, DatabaseError> {
        DeleteDb::count_dataset_data(self.inner.as_ref(), dataset_id).await
    }

    async fn list_datasets_by_owner(&self, owner_id: Uuid) -> Result<Vec<Dataset>, DatabaseError> {
        DeleteDb::list_datasets_by_owner(self.inner.as_ref(), owner_id).await
    }

    async fn list_datasets(&self) -> Result<Vec<Dataset>, DatabaseError> {
        DeleteDb::list_datasets(self.inner.as_ref()).await
    }

    async fn count_tracked_data(&self) -> Result<usize, DatabaseError> {
        DeleteDb::count_tracked_data(self.inner.as_ref()).await
    }

    async fn list_unused_data(
        &self,
        cutoff: chrono::DateTime<chrono::Utc>,
        owner_id: Option<Uuid>,
    ) -> Result<Vec<Data>, DatabaseError> {
        DeleteDb::list_unused_data(self.inner.as_ref(), cutoff, owner_id).await
    }

    async fn delete_dataset(&self, id: Uuid) -> Result<(), DatabaseError> {
        if Some(id) == self.fail_delete_of {
            return Err(DatabaseError::QueryError(
                "simulated delete_dataset failure".into(),
            ));
        }
        DeleteDb::delete_dataset(self.inner.as_ref(), id).await
    }

    async fn detach_data_from_dataset(
        &self,
        dataset_id: Uuid,
        data_id: Uuid,
    ) -> Result<(), DatabaseError> {
        DeleteDb::detach_data_from_dataset(self.inner.as_ref(), dataset_id, data_id).await
    }

    async fn delete_pipeline_runs_by_dataset(
        &self,
        dataset_id: Uuid,
    ) -> Result<u64, DatabaseError> {
        DeleteDb::delete_pipeline_runs_by_dataset(self.inner.as_ref(), dataset_id).await
    }

    async fn clear_pipeline_status_for_dataset(
        &self,
        dataset_id: Uuid,
    ) -> Result<usize, DatabaseError> {
        DeleteDb::clear_pipeline_status_for_dataset(self.inner.as_ref(), dataset_id).await
    }

    async fn clear_cognify_pipeline_status_for_data(
        &self,
        data_id: Uuid,
        dataset_id: Uuid,
    ) -> Result<(), DatabaseError> {
        DeleteDb::clear_cognify_pipeline_status_for_data(self.inner.as_ref(), data_id, dataset_id)
            .await
    }

    async fn reset_data_pipeline_status(
        &self,
        data_id: Uuid,
        dataset_id: Uuid,
        pipeline_names: &[&str],
    ) -> Result<bool, DatabaseError> {
        DeleteDb::reset_data_pipeline_status(
            self.inner.as_ref(),
            data_id,
            dataset_id,
            pipeline_names,
        )
        .await
    }

    async fn get_nodes_by_dataset(
        &self,
        dataset_id: Uuid,
    ) -> Result<Vec<GraphNode>, DatabaseError> {
        DeleteDb::get_nodes_by_dataset(self.inner.as_ref(), dataset_id).await
    }

    async fn count_nodes_by_dataset(&self, dataset_id: Uuid) -> Result<usize, DatabaseError> {
        DeleteDb::count_nodes_by_dataset(self.inner.as_ref(), dataset_id).await
    }

    async fn get_edges_by_dataset(
        &self,
        dataset_id: Uuid,
    ) -> Result<Vec<GraphEdge>, DatabaseError> {
        DeleteDb::get_edges_by_dataset(self.inner.as_ref(), dataset_id).await
    }

    async fn get_unique_nodes_for_data(
        &self,
        data_id: Uuid,
        dataset_id: Uuid,
        scope: ClaimantScope,
    ) -> Result<Vec<GraphNode>, DatabaseError> {
        DeleteDb::get_unique_nodes_for_data(self.inner.as_ref(), data_id, dataset_id, scope).await
    }

    async fn get_unique_edges_for_data(
        &self,
        data_id: Uuid,
        dataset_id: Uuid,
        scope: ClaimantScope,
    ) -> Result<Vec<GraphEdge>, DatabaseError> {
        self.mark_edges_selected();
        DeleteDb::get_unique_edges_for_data(self.inner.as_ref(), data_id, dataset_id, scope).await
    }

    async fn get_unique_nodes_for_datasets(
        &self,
        dataset_ids: &[Uuid],
    ) -> Result<Vec<GraphNode>, DatabaseError> {
        DeleteDb::get_unique_nodes_for_datasets(self.inner.as_ref(), dataset_ids).await
    }

    async fn get_unique_edges_for_datasets(
        &self,
        dataset_ids: &[Uuid],
    ) -> Result<Vec<GraphEdge>, DatabaseError> {
        self.mark_edges_selected();
        DeleteDb::get_unique_edges_for_datasets(self.inner.as_ref(), dataset_ids).await
    }

    async fn get_dataset_by_id(&self, id: Uuid) -> Result<Option<Dataset>, DatabaseError> {
        if self.fail_tenant_lookup && self.edges_selected.load(Ordering::SeqCst) {
            return Err(DatabaseError::QueryError(
                "simulated get_dataset_by_id failure".into(),
            ));
        }
        DeleteDb::get_dataset_by_id(self.inner.as_ref(), id).await
    }

    async fn get_structural_edges_for_data(
        &self,
        data_id: Uuid,
        dataset_id: Uuid,
        scope: ClaimantScope,
    ) -> Result<Vec<GraphEdge>, DatabaseError> {
        DeleteDb::get_structural_edges_for_data(self.inner.as_ref(), data_id, dataset_id, scope)
            .await
    }

    async fn delete_provenance_edges_by_ids(&self, ids: &[Uuid]) -> Result<u64, DatabaseError> {
        DeleteDb::delete_provenance_edges_by_ids(self.inner.as_ref(), ids).await
    }

    async fn get_claimed_node_slugs(
        &self,
        slugs: &[Uuid],
        dataset_id: Option<Uuid>,
    ) -> Result<Vec<Uuid>, DatabaseError> {
        DeleteDb::get_claimed_node_slugs(self.inner.as_ref(), slugs, dataset_id).await
    }

    async fn get_edge_retrieval_texts_claimed_outside_data(
        &self,
        data_id: Uuid,
        dataset_id: Uuid,
        scope: ClaimantScope,
        candidates: &[String],
    ) -> Result<Vec<String>, DatabaseError> {
        DeleteDb::get_edge_retrieval_texts_claimed_outside_data(
            self.inner.as_ref(),
            data_id,
            dataset_id,
            scope,
            candidates,
        )
        .await
    }

    async fn get_edge_retrieval_texts_claimed(
        &self,
        dataset_id: Option<Uuid>,
        candidates: &[String],
    ) -> Result<Vec<String>, DatabaseError> {
        DeleteDb::get_edge_retrieval_texts_claimed(self.inner.as_ref(), dataset_id, candidates)
            .await
    }

    async fn get_edge_retrieval_texts_claimed_outside_datasets(
        &self,
        dataset_ids: &[Uuid],
        candidates: &[String],
    ) -> Result<Vec<String>, DatabaseError> {
        DeleteDb::get_edge_retrieval_texts_claimed_outside_datasets(
            self.inner.as_ref(),
            dataset_ids,
            candidates,
        )
        .await
    }

    async fn delete_provenance_nodes_for_dataset(
        &self,
        dataset_id: Uuid,
    ) -> Result<(), DatabaseError> {
        DeleteDb::delete_provenance_nodes_for_dataset(self.inner.as_ref(), dataset_id).await
    }

    async fn delete_provenance_edges_for_dataset(
        &self,
        dataset_id: Uuid,
    ) -> Result<(), DatabaseError> {
        DeleteDb::delete_provenance_edges_for_dataset(self.inner.as_ref(), dataset_id).await
    }

    async fn delete_provenance_nodes_for_data(
        &self,
        data_id: Uuid,
        dataset_id: Uuid,
    ) -> Result<(), DatabaseError> {
        DeleteDb::delete_provenance_nodes_for_data(self.inner.as_ref(), data_id, dataset_id).await
    }

    async fn delete_provenance_edges_for_data(
        &self,
        data_id: Uuid,
        dataset_id: Uuid,
    ) -> Result<(), DatabaseError> {
        DeleteDb::delete_provenance_edges_for_data(self.inner.as_ref(), data_id, dataset_id).await
    }

    async fn get_provenance_node_count_for_data(
        &self,
        data_id: Uuid,
        dataset_id: Uuid,
    ) -> Result<usize, DatabaseError> {
        DeleteDb::get_provenance_node_count_for_data(self.inner.as_ref(), data_id, dataset_id).await
    }

    async fn get_provenance_edge_count_for_data(
        &self,
        data_id: Uuid,
        dataset_id: Uuid,
    ) -> Result<usize, DatabaseError> {
        DeleteDb::get_provenance_edge_count_for_data(self.inner.as_ref(), data_id, dataset_id).await
    }

    async fn delete_search_history_for_user(&self, user_id: Uuid) -> Result<u64, DatabaseError> {
        DeleteDb::delete_search_history_for_user(self.inner.as_ref(), user_id).await
    }

    async fn delete_all_search_history(&self) -> Result<u64, DatabaseError> {
        DeleteDb::delete_all_search_history(self.inner.as_ref()).await
    }

    async fn count_search_history_for_user(&self, user_id: Uuid) -> Result<u64, DatabaseError> {
        DeleteDb::count_search_history_for_user(self.inner.as_ref(), user_id).await
    }

    async fn count_all_search_history(&self) -> Result<u64, DatabaseError> {
        DeleteDb::count_all_search_history(self.inner.as_ref()).await
    }
}
