use async_trait::async_trait;
use cognee_models::{Data, Dataset};
use sea_orm::DatabaseConnection;
use uuid::Uuid;

use crate::ops::graph_storage::ClaimantScope;
use crate::ops::{data, datasets, edge_evidence, graph_storage, pipeline_runs, search_history};
use crate::types::{DatabaseError, GraphEdge, GraphNode};

#[async_trait]
pub trait DeleteDb: Send + Sync {
    async fn get_data(&self, id: Uuid) -> Result<Option<Data>, DatabaseError>;
    /// The canonical row id of `data_id` in `dataset_id`: the exact id, else
    /// the row whose `legacy_id` it is (Python's `resolve_data_id`).
    async fn resolve_data_id(
        &self,
        dataset_id: Uuid,
        data_id: Uuid,
    ) -> Result<Option<Uuid>, DatabaseError>;
    async fn delete_data(&self, id: Uuid) -> Result<(), DatabaseError>;
    /// How many datasets hold the row `data_id`: 1 while its `dataset_id`
    /// is set, 0 once it is detached (rows are dataset-scoped).
    async fn count_data_dataset_links(&self, data_id: Uuid) -> Result<usize, DatabaseError>;
    /// The dataset that holds `data_id` (empty when detached or missing).
    async fn list_datasets_for_data(&self, data_id: Uuid) -> Result<Vec<Dataset>, DatabaseError>;
    /// How many `Data` rows reference `location` as their raw or original
    /// data location. Rows of the same content in several datasets share one
    /// content-addressed file, so the file is removed only when no row
    /// references it (Python `remove_data_file_if_unreferenced`).
    async fn count_data_location_references(&self, location: &str) -> Result<usize, DatabaseError>;

    /// The `dataset_id` of every `Data` row whose `system_metadata` is a
    /// code-repository stamp (`source == "code_repo"`) naming exactly
    /// `repo_path` — one entry per row. The delete path removes a cognee
    /// clone, and a dataset's `.enola-<dataset_id>` snapshot inside a
    /// repository, only once no row references them.
    ///
    /// The default scans every dataset's rows through
    /// [`Self::list_datasets`] and [`Self::get_dataset_data`] (so it never
    /// sees a detached row); the `DatabaseConnection` impl runs one query.
    async fn list_code_repo_path_references(
        &self,
        repo_path: &str,
    ) -> Result<Vec<Option<Uuid>>, DatabaseError> {
        let mut references = Vec::new();
        for dataset in self.list_datasets().await? {
            for row in self.get_dataset_data(dataset.id).await? {
                if data::is_code_repo_stamp_for(row.system_metadata.as_deref(), repo_path) {
                    references.push(row.dataset_id.or(Some(dataset.id)));
                }
            }
        }
        Ok(references)
    }

    async fn get_dataset_data(&self, dataset_id: Uuid) -> Result<Vec<Data>, DatabaseError>;
    /// Count the number of data items linked to a dataset without loading them.
    async fn count_dataset_data(&self, dataset_id: Uuid) -> Result<usize, DatabaseError>;
    async fn list_datasets_by_owner(&self, owner_id: Uuid) -> Result<Vec<Dataset>, DatabaseError>;
    async fn list_datasets(&self) -> Result<Vec<Dataset>, DatabaseError>;
    /// How many Data rows have a `last_accessed` timestamp, across every
    /// owner (Python `cleanup_unused_data`'s tracking check).
    async fn count_tracked_data(&self) -> Result<usize, DatabaseError>;
    /// The Data rows not accessed since `cutoff` (`last_accessed < cutoff` or
    /// never), limited to the datasets `owner_id` owns when given (Python
    /// `_cleanup_via_sql`). Oldest first.
    async fn list_unused_data(
        &self,
        cutoff: chrono::DateTime<chrono::Utc>,
        owner_id: Option<Uuid>,
    ) -> Result<Vec<Data>, DatabaseError>;
    /// The dataset named `name` owned by `owner_id` in `tenant_id`, with
    /// **strict** tenant equality (`None` matches only a tenant-less row) —
    /// Python's `get_dataset_ids` rule
    /// (`cognee/modules/data/methods/get_dataset_ids.py:30-34@37f788bd2`).
    /// This is the only by-name dataset lookup: the tenant-loose variant was
    /// removed (SDK-936), so a name never resolves across tenants.
    ///
    /// The default filters [`Self::list_datasets_by_owner`] and is correct for
    /// any implementation; override it with a point query.
    async fn get_dataset_by_name_in_tenant(
        &self,
        name: &str,
        owner_id: Uuid,
        tenant_id: Option<Uuid>,
    ) -> Result<Option<Dataset>, DatabaseError> {
        Ok(self
            .list_datasets_by_owner(owner_id)
            .await?
            .into_iter()
            .find(|ds| ds.name == name && ds.tenant_id == tenant_id))
    }

    /// The datasets among `ids` that exist, in `ids` order (duplicates and
    /// missing ids dropped). The default looks each id up with
    /// [`Self::get_dataset_by_id`]; override it with a batch query.
    async fn get_datasets_by_ids(&self, ids: &[Uuid]) -> Result<Vec<Dataset>, DatabaseError> {
        let mut seen = std::collections::HashSet::with_capacity(ids.len());
        let mut out = Vec::with_capacity(ids.len());
        for id in ids {
            if seen.insert(*id)
                && let Some(ds) = self.get_dataset_by_id(*id).await?
            {
                out.push(ds);
            }
        }
        Ok(out)
    }
    /// A dataset by id, whoever owns it. Defaults to scanning
    /// [`Self::list_datasets`]; implementations with an indexed lookup
    /// override it.
    async fn get_dataset_by_id(&self, id: Uuid) -> Result<Option<Dataset>, DatabaseError> {
        Ok(self
            .list_datasets()
            .await?
            .into_iter()
            .find(|dataset| dataset.id == id))
    }
    async fn delete_dataset(&self, id: Uuid) -> Result<(), DatabaseError>;
    async fn detach_data_from_dataset(
        &self,
        dataset_id: Uuid,
        data_id: Uuid,
    ) -> Result<(), DatabaseError>;

    // ------------------------------------------------------------------
    // Pipeline cleanup methods
    // ------------------------------------------------------------------

    /// Delete all `pipeline_runs` rows for a given dataset.
    ///
    /// Needed for data-scoped deletion where the dataset itself is not deleted
    /// (FK cascade does not fire) but its run history no longer describes it.
    async fn delete_pipeline_runs_by_dataset(&self, dataset_id: Uuid)
    -> Result<u64, DatabaseError>;

    /// Clear `pipeline_status` JSON entries keyed by `dataset_id` from all
    /// `Data` records of that dataset.
    ///
    /// Must be called before the rows are detached from the dataset.
    async fn clear_pipeline_status_for_dataset(
        &self,
        dataset_id: Uuid,
    ) -> Result<usize, DatabaseError>;

    /// Clear only the `cognify_pipeline` key from the `pipeline_status` JSON
    /// of a single Data record, removing only the entry keyed by `dataset_id`.
    async fn clear_cognify_pipeline_status_for_data(
        &self,
        data_id: Uuid,
        dataset_id: Uuid,
    ) -> Result<(), DatabaseError>;

    /// Clear the named pipelines' entries for `dataset_id` from a single Data
    /// record's `pipeline_status`, keeping every other entry (Python
    /// `reset_data_pipeline_status(data_id, dataset_id, pipeline_names=...)`).
    /// A missing row is a no-op. Returns whether the row changed.
    async fn reset_data_pipeline_status(
        &self,
        data_id: Uuid,
        dataset_id: Uuid,
        pipeline_names: &[&str],
    ) -> Result<bool, DatabaseError>;

    /// Remove the `provenance_edge_evidence` rows of a dataset, or of one data
    /// item in it. The rows have no foreign key, so the memory-only forget
    /// (which keeps the `Data` rows) sweeps them explicitly. Returns the
    /// number removed.
    async fn delete_edge_evidence(
        &self,
        dataset_id: Uuid,
        data_id: Option<Uuid>,
    ) -> Result<u64, DatabaseError>;

    // ------------------------------------------------------------------
    // Graph provenance methods
    // ------------------------------------------------------------------

    /// Get all provenance node rows for a dataset.
    async fn get_nodes_by_dataset(&self, dataset_id: Uuid)
    -> Result<Vec<GraphNode>, DatabaseError>;

    /// Count the provenance node rows of a dataset without loading them.
    async fn count_nodes_by_dataset(&self, dataset_id: Uuid) -> Result<usize, DatabaseError>;

    /// Get all provenance edge rows for a dataset.
    async fn get_edges_by_dataset(&self, dataset_id: Uuid)
    -> Result<Vec<GraphEdge>, DatabaseError>;

    /// Get nodes belonging to `(data_id, dataset_id)` whose slug no other owner
    /// claims, with "other owner" as `scope` defines it (see
    /// [`ClaimantScope`]). Safe for targeted deletion.
    async fn get_unique_nodes_for_data(
        &self,
        data_id: Uuid,
        dataset_id: Uuid,
        scope: ClaimantScope,
    ) -> Result<Vec<GraphNode>, DatabaseError>;

    /// Get edges belonging to `(data_id, dataset_id)` whose slug no other owner
    /// claims under `scope`.
    async fn get_unique_edges_for_data(
        &self,
        data_id: Uuid,
        dataset_id: Uuid,
        scope: ClaimantScope,
    ) -> Result<Vec<GraphEdge>, DatabaseError>;

    /// Node rows of `dataset_ids` whose slug no row of another dataset claims:
    /// what a delete of those datasets may remove from a shared store.
    async fn get_unique_nodes_for_datasets(
        &self,
        dataset_ids: &[Uuid],
    ) -> Result<Vec<GraphNode>, DatabaseError>;

    /// Edge rows of `dataset_ids` whose slug no row of another dataset claims.
    async fn get_unique_edges_for_datasets(
        &self,
        dataset_ids: &[Uuid],
    ) -> Result<Vec<GraphEdge>, DatabaseError>;

    /// Structural edge rows (`is_part_of`, `contains`, ...) that cognify wrote
    /// with a nil `data_id` but that belong to `(data_id, dataset_id)` because
    /// one of their endpoints is exclusive to it. Selected through their
    /// endpoints because the `data_id` column does not name them, so this must
    /// be called before the item's node rows are deleted. Exclusivity is decided
    /// under `scope`, as [`Self::get_unique_nodes_for_data`] decides it.
    async fn get_structural_edges_for_data(
        &self,
        data_id: Uuid,
        dataset_id: Uuid,
        scope: ClaimantScope,
    ) -> Result<Vec<GraphEdge>, DatabaseError>;

    /// Delete the provenance edge rows with these ids, returning how many
    /// rows were actually deleted.
    async fn delete_provenance_edges_by_ids(&self, ids: &[Uuid]) -> Result<u64, DatabaseError>;

    /// The members of `slugs` any node row still names (a legacy
    /// nil-`data_id` row included), in `dataset_id` when given and in any
    /// dataset otherwise: what the hard delete's degree-one `Entity` and
    /// `EntityType` sweep keeps (SDK-1694 O6, O9).
    ///
    /// Required, with no default: an implementation that answered "nothing"
    /// would let a hard delete sweep an entity or a type a surviving document
    /// still claims, such as another document's ontology class. One without
    /// a provenance ledger has no claim to keep a node for and may return an
    /// empty list on purpose.
    async fn get_claimed_node_slugs(
        &self,
        slugs: &[Uuid],
        dataset_id: Option<Uuid>,
    ) -> Result<Vec<Uuid>, DatabaseError>;

    /// The subset of `candidates` (`EdgeType` retrieval texts) still claimed
    /// by edge rows that survive the deletion of `(data_id, dataset_id)`.
    ///
    /// A row claims a candidate when its retrieval text maps to the same
    /// `EdgeType` point (`EdgeType::point_id_for`), not only when the texts
    /// are equal: the id hashes the normalised text, so a surviving
    /// `"Alice Uses SQLite."` claims `"alice uses sqlite."` (SDK-2001). This
    /// holds for all three claim lookups here. Without a graph database the
    /// delete has no other check, so an implementation that compares raw text
    /// frees a point a survivor still uses.
    async fn get_edge_retrieval_texts_claimed_outside_data(
        &self,
        data_id: Uuid,
        dataset_id: Uuid,
        scope: ClaimantScope,
        candidates: &[String],
    ) -> Result<Vec<String>, DatabaseError>;

    /// The subset of `candidates` still claimed by edge rows outside
    /// `dataset_ids`, which survive the deletion of those datasets. Claims
    /// match on the point id, as in
    /// [`Self::get_edge_retrieval_texts_claimed_outside_data`].
    async fn get_edge_retrieval_texts_claimed_outside_datasets(
        &self,
        dataset_ids: &[Uuid],
        candidates: &[String],
    ) -> Result<Vec<String>, DatabaseError>;

    /// The subset of `candidates` still claimed by any edge row, in
    /// `dataset_id` when given and in any dataset otherwise: what the hard
    /// delete's degree-one sweep keeps the `EdgeType` point of (SDK-709).
    /// Claims match on the point id, as in
    /// [`Self::get_edge_retrieval_texts_claimed_outside_data`].
    ///
    /// Required, with no default, for the reason
    /// [`Self::get_claimed_node_slugs`] is: one without a provenance ledger
    /// has no claim and may return an empty list on purpose.
    async fn get_edge_retrieval_texts_claimed(
        &self,
        dataset_id: Option<Uuid>,
        candidates: &[String],
    ) -> Result<Vec<String>, DatabaseError>;

    /// Delete all provenance node rows for a dataset.
    async fn delete_provenance_nodes_for_dataset(
        &self,
        dataset_id: Uuid,
    ) -> Result<(), DatabaseError>;

    /// Delete all provenance edge rows for a dataset.
    async fn delete_provenance_edges_for_dataset(
        &self,
        dataset_id: Uuid,
    ) -> Result<(), DatabaseError>;

    /// Delete provenance node rows for a specific `(data_id, dataset_id)` pair.
    async fn delete_provenance_nodes_for_data(
        &self,
        data_id: Uuid,
        dataset_id: Uuid,
    ) -> Result<(), DatabaseError>;

    /// Delete provenance edge rows for a specific `(data_id, dataset_id)` pair.
    async fn delete_provenance_edges_for_data(
        &self,
        data_id: Uuid,
        dataset_id: Uuid,
    ) -> Result<(), DatabaseError>;

    /// Count provenance node rows for a specific `(data_id, dataset_id)` pair.
    async fn get_provenance_node_count_for_data(
        &self,
        data_id: Uuid,
        dataset_id: Uuid,
    ) -> Result<usize, DatabaseError>;

    /// Count provenance edge rows for a specific `(data_id, dataset_id)` pair.
    async fn get_provenance_edge_count_for_data(
        &self,
        data_id: Uuid,
        dataset_id: Uuid,
    ) -> Result<usize, DatabaseError>;

    // ------------------------------------------------------------------
    // Search history cleanup methods
    // ------------------------------------------------------------------

    /// Delete all search history (queries + cascaded results) for a user.
    ///
    /// Returns the number of deleted query rows.
    async fn delete_search_history_for_user(&self, user_id: Uuid) -> Result<u64, DatabaseError>;

    /// Delete all search history (queries + cascaded results).
    ///
    /// Returns the number of deleted query rows.
    async fn delete_all_search_history(&self) -> Result<u64, DatabaseError>;

    /// Count search history query rows for a specific user.
    async fn count_search_history_for_user(&self, user_id: Uuid) -> Result<u64, DatabaseError>;

    /// Count all search history query rows.
    async fn count_all_search_history(&self) -> Result<u64, DatabaseError>;
}

#[async_trait]
impl DeleteDb for DatabaseConnection {
    async fn get_data(&self, id: Uuid) -> Result<Option<Data>, DatabaseError> {
        data::get_data(self, id).await
    }

    async fn resolve_data_id(
        &self,
        dataset_id: Uuid,
        data_id: Uuid,
    ) -> Result<Option<Uuid>, DatabaseError> {
        data::resolve_data_id(self, dataset_id, data_id).await
    }

    async fn delete_data(&self, id: Uuid) -> Result<(), DatabaseError> {
        data::delete_data(self, id).await
    }

    async fn delete_edge_evidence(
        &self,
        dataset_id: Uuid,
        data_id: Option<Uuid>,
    ) -> Result<u64, DatabaseError> {
        edge_evidence::delete_edge_evidence(self, dataset_id, data_id).await
    }

    async fn count_data_dataset_links(&self, data_id: Uuid) -> Result<usize, DatabaseError> {
        data::count_data_dataset_links(self, data_id).await
    }

    async fn list_datasets_for_data(&self, data_id: Uuid) -> Result<Vec<Dataset>, DatabaseError> {
        data::list_datasets_for_data(self, data_id).await
    }

    async fn count_data_location_references(&self, location: &str) -> Result<usize, DatabaseError> {
        data::count_data_location_references(self, location).await
    }

    async fn list_code_repo_path_references(
        &self,
        repo_path: &str,
    ) -> Result<Vec<Option<Uuid>>, DatabaseError> {
        data::list_code_repo_path_references(self, repo_path).await
    }

    async fn get_dataset_data(&self, dataset_id: Uuid) -> Result<Vec<Data>, DatabaseError> {
        datasets::get_dataset_data(self, dataset_id).await
    }

    async fn count_dataset_data(&self, dataset_id: Uuid) -> Result<usize, DatabaseError> {
        datasets::count_dataset_data(self, dataset_id).await
    }

    async fn list_datasets_by_owner(&self, owner_id: Uuid) -> Result<Vec<Dataset>, DatabaseError> {
        datasets::list_datasets_by_owner(self, owner_id).await
    }

    async fn list_datasets(&self) -> Result<Vec<Dataset>, DatabaseError> {
        datasets::list_datasets(self).await
    }

    async fn count_tracked_data(&self) -> Result<usize, DatabaseError> {
        data::count_tracked_data(self).await
    }

    async fn list_unused_data(
        &self,
        cutoff: chrono::DateTime<chrono::Utc>,
        owner_id: Option<Uuid>,
    ) -> Result<Vec<Data>, DatabaseError> {
        let dataset_ids: Option<Vec<Uuid>> = match owner_id {
            Some(owner_id) => Some(
                datasets::list_datasets_by_owner(self, owner_id)
                    .await?
                    .into_iter()
                    .map(|ds| ds.id)
                    .collect(),
            ),
            None => None,
        };
        data::list_unused_data(self, cutoff, dataset_ids.as_deref()).await
    }

    async fn get_dataset_by_name_in_tenant(
        &self,
        name: &str,
        owner_id: Uuid,
        tenant_id: Option<Uuid>,
    ) -> Result<Option<Dataset>, DatabaseError> {
        datasets::get_dataset_by_name_in_tenant(self, name, owner_id, tenant_id).await
    }

    async fn get_datasets_by_ids(&self, ids: &[Uuid]) -> Result<Vec<Dataset>, DatabaseError> {
        datasets::get_datasets_by_ids(self, ids).await
    }

    async fn get_dataset_by_id(&self, id: Uuid) -> Result<Option<Dataset>, DatabaseError> {
        datasets::get_dataset(self, id).await
    }

    async fn delete_dataset(&self, id: Uuid) -> Result<(), DatabaseError> {
        datasets::delete_dataset(self, id).await
    }

    async fn detach_data_from_dataset(
        &self,
        dataset_id: Uuid,
        data_id: Uuid,
    ) -> Result<(), DatabaseError> {
        datasets::detach_data_from_dataset(self, dataset_id, data_id).await
    }

    // ------------------------------------------------------------------
    // Pipeline cleanup
    // ------------------------------------------------------------------

    async fn delete_pipeline_runs_by_dataset(
        &self,
        dataset_id: Uuid,
    ) -> Result<u64, DatabaseError> {
        pipeline_runs::delete_pipeline_runs_by_dataset(self, dataset_id).await
    }

    async fn clear_pipeline_status_for_dataset(
        &self,
        dataset_id: Uuid,
    ) -> Result<usize, DatabaseError> {
        data::clear_pipeline_status_for_dataset(self, dataset_id).await
    }

    async fn clear_cognify_pipeline_status_for_data(
        &self,
        data_id: Uuid,
        dataset_id: Uuid,
    ) -> Result<(), DatabaseError> {
        data::clear_cognify_pipeline_status_for_data(self, data_id, dataset_id).await
    }

    async fn reset_data_pipeline_status(
        &self,
        data_id: Uuid,
        dataset_id: Uuid,
        pipeline_names: &[&str],
    ) -> Result<bool, DatabaseError> {
        data::clear_pipeline_status_for_data(self, data_id, dataset_id, pipeline_names).await
    }

    // ------------------------------------------------------------------
    // Graph provenance
    // ------------------------------------------------------------------

    async fn get_nodes_by_dataset(
        &self,
        dataset_id: Uuid,
    ) -> Result<Vec<GraphNode>, DatabaseError> {
        graph_storage::get_nodes_by_dataset(self, dataset_id).await
    }

    async fn count_nodes_by_dataset(&self, dataset_id: Uuid) -> Result<usize, DatabaseError> {
        graph_storage::count_nodes_by_dataset(self, dataset_id).await
    }

    async fn get_edges_by_dataset(
        &self,
        dataset_id: Uuid,
    ) -> Result<Vec<GraphEdge>, DatabaseError> {
        graph_storage::get_edges_by_dataset(self, dataset_id).await
    }

    async fn get_unique_nodes_for_data(
        &self,
        data_id: Uuid,
        dataset_id: Uuid,
        scope: ClaimantScope,
    ) -> Result<Vec<GraphNode>, DatabaseError> {
        graph_storage::get_unique_nodes_for_data(self, data_id, dataset_id, scope).await
    }

    async fn get_unique_edges_for_data(
        &self,
        data_id: Uuid,
        dataset_id: Uuid,
        scope: ClaimantScope,
    ) -> Result<Vec<GraphEdge>, DatabaseError> {
        graph_storage::get_unique_edges_for_data(self, data_id, dataset_id, scope).await
    }

    async fn get_unique_nodes_for_datasets(
        &self,
        dataset_ids: &[Uuid],
    ) -> Result<Vec<GraphNode>, DatabaseError> {
        graph_storage::get_unique_nodes_for_datasets(self, dataset_ids).await
    }

    async fn get_unique_edges_for_datasets(
        &self,
        dataset_ids: &[Uuid],
    ) -> Result<Vec<GraphEdge>, DatabaseError> {
        graph_storage::get_unique_edges_for_datasets(self, dataset_ids).await
    }

    async fn get_structural_edges_for_data(
        &self,
        data_id: Uuid,
        dataset_id: Uuid,
        scope: ClaimantScope,
    ) -> Result<Vec<GraphEdge>, DatabaseError> {
        graph_storage::get_structural_edges_for_data(self, data_id, dataset_id, scope).await
    }

    async fn delete_provenance_edges_by_ids(&self, ids: &[Uuid]) -> Result<u64, DatabaseError> {
        graph_storage::delete_edges_by_ids(self, ids).await
    }

    async fn get_claimed_node_slugs(
        &self,
        slugs: &[Uuid],
        dataset_id: Option<Uuid>,
    ) -> Result<Vec<Uuid>, DatabaseError> {
        graph_storage::get_claimed_node_slugs(self, slugs, dataset_id).await
    }

    async fn get_edge_retrieval_texts_claimed_outside_data(
        &self,
        data_id: Uuid,
        dataset_id: Uuid,
        scope: ClaimantScope,
        candidates: &[String],
    ) -> Result<Vec<String>, DatabaseError> {
        graph_storage::get_edge_retrieval_texts_claimed_outside_data(
            self, data_id, dataset_id, scope, candidates,
        )
        .await
    }

    async fn get_edge_retrieval_texts_claimed(
        &self,
        dataset_id: Option<Uuid>,
        candidates: &[String],
    ) -> Result<Vec<String>, DatabaseError> {
        graph_storage::get_edge_retrieval_texts_claimed(self, dataset_id, candidates).await
    }

    async fn get_edge_retrieval_texts_claimed_outside_datasets(
        &self,
        dataset_ids: &[Uuid],
        candidates: &[String],
    ) -> Result<Vec<String>, DatabaseError> {
        graph_storage::get_edge_retrieval_texts_claimed_outside_datasets(
            self,
            dataset_ids,
            candidates,
        )
        .await
    }

    async fn delete_provenance_nodes_for_dataset(
        &self,
        dataset_id: Uuid,
    ) -> Result<(), DatabaseError> {
        graph_storage::delete_nodes_by_dataset(self, dataset_id).await
    }

    async fn delete_provenance_edges_for_dataset(
        &self,
        dataset_id: Uuid,
    ) -> Result<(), DatabaseError> {
        graph_storage::delete_edges_by_dataset(self, dataset_id).await
    }

    async fn delete_provenance_nodes_for_data(
        &self,
        data_id: Uuid,
        dataset_id: Uuid,
    ) -> Result<(), DatabaseError> {
        graph_storage::delete_nodes_for_data(self, data_id, dataset_id).await
    }

    async fn delete_provenance_edges_for_data(
        &self,
        data_id: Uuid,
        dataset_id: Uuid,
    ) -> Result<(), DatabaseError> {
        graph_storage::delete_edges_for_data(self, data_id, dataset_id).await
    }

    async fn get_provenance_node_count_for_data(
        &self,
        data_id: Uuid,
        dataset_id: Uuid,
    ) -> Result<usize, DatabaseError> {
        graph_storage::count_nodes_for_data(self, data_id, dataset_id).await
    }

    async fn get_provenance_edge_count_for_data(
        &self,
        data_id: Uuid,
        dataset_id: Uuid,
    ) -> Result<usize, DatabaseError> {
        graph_storage::count_edges_for_data(self, data_id, dataset_id).await
    }

    // ------------------------------------------------------------------
    // Search history cleanup
    // ------------------------------------------------------------------

    async fn delete_search_history_for_user(&self, user_id: Uuid) -> Result<u64, DatabaseError> {
        search_history::delete_queries_by_user(self, user_id).await
    }

    async fn delete_all_search_history(&self) -> Result<u64, DatabaseError> {
        search_history::delete_all_queries(self).await
    }

    async fn count_search_history_for_user(&self, user_id: Uuid) -> Result<u64, DatabaseError> {
        search_history::count_queries_by_user(self, user_id).await
    }

    async fn count_all_search_history(&self) -> Result<u64, DatabaseError> {
        search_history::count_all_queries(self).await
    }
}
