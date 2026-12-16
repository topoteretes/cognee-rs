use std::collections::BTreeSet;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use sea_orm::DatabaseConnection;
use uuid::Uuid;

use crate::ops::edge_evidence;
use crate::ops::graph_storage::RunScope;
use crate::ops::{data, graph_storage, pipeline_runs};
use crate::types::{DatabaseError, EdgeEvidence, GraphEdge, GraphNode, PipelineRun};

/// The relational provenance ledger cognify writes and run rollback reads:
/// which graph nodes and edges each pipeline run produced, per data item,
/// which data items a run completed, and the dataset-level run rows.
#[async_trait]
pub trait ProvenanceDb: Send + Sync {
    /// Upsert the provenance rows for a batch of graph nodes and edges, in one
    /// transaction.
    async fn upsert_provenance_graph(
        &self,
        nodes: &[GraphNode],
        edges: &[GraphEdge],
    ) -> Result<(), DatabaseError>;

    /// Edges of `dataset_id` recorded after `since` (all when `None`), oldest
    /// first, at most `limit`.
    async fn get_edges_since(
        &self,
        dataset_id: Uuid,
        since: Option<DateTime<Utc>>,
        limit: u64,
    ) -> Result<Vec<GraphEdge>, DatabaseError>;

    /// Record which chunks support which graph edges
    /// (`provenance_edge_evidence`), idempotently by row id, in one
    /// transaction. Returns the number of rows offered.
    async fn insert_edge_evidence(&self, rows: &[EdgeEvidence]) -> Result<u64, DatabaseError>;

    /// Detach the edge evidence `data_ids` recorded under `pipeline_run_id`
    /// in the dataset from that run, so it stays readable after the run
    /// errored (Python `keep_completed_items_evidence`). Returns the number of
    /// rows changed.
    async fn keep_completed_items_evidence(
        &self,
        dataset_id: Uuid,
        pipeline_run_id: Uuid,
        data_ids: &[Uuid],
    ) -> Result<u64, DatabaseError>;

    /// Move the ledger rows run `from` wrote in the dataset — all, or those
    /// naming `data_ids` — to run `to`; returns the rows moved. See
    /// [`graph_storage::retag_run_rows`].
    async fn retag_run_rows(
        &self,
        from: Uuid,
        dataset_id: Uuid,
        data_ids: Option<&[Uuid]>,
        to: Uuid,
    ) -> Result<u64, DatabaseError>;

    /// Move run `from`'s nil-`data_id` rows in the dataset that a non-nil row
    /// of the same artifact outside `from` stands beside to run `to`; returns
    /// the rows moved. See [`graph_storage::retag_guarded_nil_rows`].
    async fn retag_guarded_nil_rows(
        &self,
        from: Uuid,
        dataset_id: Uuid,
        to: Uuid,
    ) -> Result<u64, DatabaseError>;

    /// The recorded nodes with these ids.
    async fn get_nodes_by_ids(&self, ids: &[String]) -> Result<Vec<GraphNode>, DatabaseError>;

    /// Data items the run touched within the scope.
    async fn get_data_ids_for_run(&self, scope: &RunScope<'_>) -> Result<Vec<Uuid>, DatabaseError>;

    /// Nodes only this run (within the scope) produced.
    async fn get_unique_nodes_for_run(
        &self,
        scope: &RunScope<'_>,
    ) -> Result<Vec<GraphNode>, DatabaseError>;

    /// Edges only this run (within the scope) produced.
    async fn get_unique_edges_for_run(
        &self,
        scope: &RunScope<'_>,
    ) -> Result<Vec<GraphEdge>, DatabaseError>;

    /// Delete the run's node provenance rows within the scope; returns the
    /// number removed.
    async fn delete_nodes_for_run(&self, scope: &RunScope<'_>) -> Result<u64, DatabaseError>;

    /// Delete the run's edge provenance rows within the scope; returns the
    /// number removed.
    async fn delete_edges_for_run(&self, scope: &RunScope<'_>) -> Result<u64, DatabaseError>;

    /// `EdgeType` retrieval texts (nonblank `edge_text` attribute, else the
    /// relationship name) that edge rows outside the scope still claim.
    async fn get_edge_retrieval_texts_claimed_outside_run(
        &self,
        scope: &RunScope<'_>,
    ) -> Result<Vec<String>, DatabaseError>;

    /// Record the data item's token count.
    async fn update_data_token_count(
        &self,
        data_id: Uuid,
        token_count: i64,
    ) -> Result<(), DatabaseError>;

    /// Mark the data item's cognify pipeline status complete for the dataset.
    async fn mark_cognify_pipeline_status_complete(
        &self,
        data_id: Uuid,
        dataset_id: Uuid,
    ) -> Result<(), DatabaseError>;

    /// Mark the data item complete for the dataset under the named pipeline's
    /// `pipeline_status` entry (e.g. `code_graph_pipeline`).
    async fn mark_pipeline_status_complete(
        &self,
        data_id: Uuid,
        dataset_id: Uuid,
        pipeline_name: &str,
    ) -> Result<(), DatabaseError>;

    /// [`Self::mark_cognify_pipeline_status_complete`] bound to the content
    /// the run processed: the marker is written only while the row's
    /// `content_hash` still equals `content_hash`, and dropped otherwise, so a
    /// run over content that a pinned re-add has since replaced cannot mark the
    /// new content complete. See
    /// [`data::mark_cognify_pipeline_status_complete_for_content`].
    async fn mark_cognify_pipeline_status_complete_for_content(
        &self,
        data_id: Uuid,
        dataset_id: Uuid,
        content_hash: &str,
    ) -> Result<(), DatabaseError>;

    /// [`Self::mark_pipeline_status_complete`] bound to the content the
    /// pipeline processed, as
    /// [`Self::mark_cognify_pipeline_status_complete_for_content`] is.
    async fn mark_pipeline_status_complete_for_content(
        &self,
        data_id: Uuid,
        dataset_id: Uuid,
        pipeline_name: &str,
        content_hash: &str,
    ) -> Result<(), DatabaseError>;

    /// Clear the named pipelines' completion entries for the dataset from the
    /// data item's `pipeline_status` (Python `reset_data_pipeline_status(...,
    /// pipeline_names=...)`), so the next run of those pipelines processes it
    /// again.
    async fn clear_pipeline_status_for_data(
        &self,
        data_id: Uuid,
        dataset_id: Uuid,
        pipeline_names: &[&str],
    ) -> Result<(), DatabaseError>;

    /// Which of `data_ids` cognify already completed in the dataset.
    async fn get_cognify_completed_data_ids(
        &self,
        dataset_id: Uuid,
        data_ids: &[Uuid],
    ) -> Result<BTreeSet<Uuid>, DatabaseError>;

    /// Which of `data_ids` carry the named pipeline's completion marker in
    /// the dataset (e.g. `indexing_pipeline`).
    async fn get_pipeline_completed_data_ids(
        &self,
        dataset_id: Uuid,
        data_ids: &[Uuid],
        pipeline_name: &str,
    ) -> Result<BTreeSet<Uuid>, DatabaseError>;

    /// Append one `pipeline_runs` row.
    async fn create_pipeline_run(&self, run: PipelineRun) -> Result<PipelineRun, DatabaseError>;

    /// The newest `pipeline_runs` row of the pipeline for the dataset.
    async fn get_latest_pipeline_run(
        &self,
        pipeline_name: &str,
        dataset_id: Uuid,
    ) -> Result<Option<PipelineRun>, DatabaseError>;
}

#[async_trait]
impl ProvenanceDb for DatabaseConnection {
    async fn upsert_provenance_graph(
        &self,
        nodes: &[GraphNode],
        edges: &[GraphEdge],
    ) -> Result<(), DatabaseError> {
        graph_storage::upsert_provenance_graph(self, nodes, edges).await
    }

    async fn get_edges_since(
        &self,
        dataset_id: Uuid,
        since: Option<DateTime<Utc>>,
        limit: u64,
    ) -> Result<Vec<GraphEdge>, DatabaseError> {
        graph_storage::get_edges_since(self, dataset_id, since, limit).await
    }

    async fn insert_edge_evidence(&self, rows: &[EdgeEvidence]) -> Result<u64, DatabaseError> {
        edge_evidence::insert_edge_evidence(self, rows).await
    }

    async fn keep_completed_items_evidence(
        &self,
        dataset_id: Uuid,
        pipeline_run_id: Uuid,
        data_ids: &[Uuid],
    ) -> Result<u64, DatabaseError> {
        edge_evidence::keep_completed_items_evidence(self, dataset_id, pipeline_run_id, data_ids)
            .await
    }

    async fn retag_run_rows(
        &self,
        from: Uuid,
        dataset_id: Uuid,
        data_ids: Option<&[Uuid]>,
        to: Uuid,
    ) -> Result<u64, DatabaseError> {
        graph_storage::retag_run_rows(self, from, dataset_id, data_ids, to).await
    }

    async fn retag_guarded_nil_rows(
        &self,
        from: Uuid,
        dataset_id: Uuid,
        to: Uuid,
    ) -> Result<u64, DatabaseError> {
        graph_storage::retag_guarded_nil_rows(self, from, dataset_id, to).await
    }

    async fn get_nodes_by_ids(&self, ids: &[String]) -> Result<Vec<GraphNode>, DatabaseError> {
        graph_storage::get_nodes_by_ids(self, ids).await
    }

    async fn get_data_ids_for_run(&self, scope: &RunScope<'_>) -> Result<Vec<Uuid>, DatabaseError> {
        graph_storage::get_data_ids_for_run(self, scope).await
    }

    async fn get_unique_nodes_for_run(
        &self,
        scope: &RunScope<'_>,
    ) -> Result<Vec<GraphNode>, DatabaseError> {
        graph_storage::get_unique_nodes_for_run(self, scope).await
    }

    async fn get_unique_edges_for_run(
        &self,
        scope: &RunScope<'_>,
    ) -> Result<Vec<GraphEdge>, DatabaseError> {
        graph_storage::get_unique_edges_for_run(self, scope).await
    }

    async fn delete_nodes_for_run(&self, scope: &RunScope<'_>) -> Result<u64, DatabaseError> {
        graph_storage::delete_nodes_for_run(self, scope).await
    }

    async fn delete_edges_for_run(&self, scope: &RunScope<'_>) -> Result<u64, DatabaseError> {
        graph_storage::delete_edges_for_run(self, scope).await
    }

    async fn get_edge_retrieval_texts_claimed_outside_run(
        &self,
        scope: &RunScope<'_>,
    ) -> Result<Vec<String>, DatabaseError> {
        graph_storage::get_edge_retrieval_texts_claimed_outside_run(self, scope).await
    }

    async fn update_data_token_count(
        &self,
        data_id: Uuid,
        token_count: i64,
    ) -> Result<(), DatabaseError> {
        data::update_data_token_count(self, data_id, token_count).await
    }

    async fn mark_cognify_pipeline_status_complete(
        &self,
        data_id: Uuid,
        dataset_id: Uuid,
    ) -> Result<(), DatabaseError> {
        data::mark_cognify_pipeline_status_complete(self, data_id, dataset_id).await
    }

    async fn mark_pipeline_status_complete(
        &self,
        data_id: Uuid,
        dataset_id: Uuid,
        pipeline_name: &str,
    ) -> Result<(), DatabaseError> {
        data::mark_pipeline_status_complete(self, data_id, dataset_id, pipeline_name).await
    }

    async fn mark_cognify_pipeline_status_complete_for_content(
        &self,
        data_id: Uuid,
        dataset_id: Uuid,
        content_hash: &str,
    ) -> Result<(), DatabaseError> {
        data::mark_cognify_pipeline_status_complete_for_content(
            self,
            data_id,
            dataset_id,
            content_hash,
        )
        .await
    }

    async fn mark_pipeline_status_complete_for_content(
        &self,
        data_id: Uuid,
        dataset_id: Uuid,
        pipeline_name: &str,
        content_hash: &str,
    ) -> Result<(), DatabaseError> {
        data::mark_pipeline_status_complete_for_content(
            self,
            data_id,
            dataset_id,
            pipeline_name,
            content_hash,
        )
        .await
    }

    async fn clear_pipeline_status_for_data(
        &self,
        data_id: Uuid,
        dataset_id: Uuid,
        pipeline_names: &[&str],
    ) -> Result<(), DatabaseError> {
        data::clear_pipeline_status_for_data(self, data_id, dataset_id, pipeline_names)
            .await
            .map(|_| ())
    }

    async fn get_cognify_completed_data_ids(
        &self,
        dataset_id: Uuid,
        data_ids: &[Uuid],
    ) -> Result<BTreeSet<Uuid>, DatabaseError> {
        data::get_cognify_completed_data_ids(self, dataset_id, data_ids).await
    }

    async fn get_pipeline_completed_data_ids(
        &self,
        dataset_id: Uuid,
        data_ids: &[Uuid],
        pipeline_name: &str,
    ) -> Result<BTreeSet<Uuid>, DatabaseError> {
        data::get_pipeline_completed_data_ids(self, dataset_id, data_ids, pipeline_name).await
    }

    async fn create_pipeline_run(&self, run: PipelineRun) -> Result<PipelineRun, DatabaseError> {
        pipeline_runs::create_pipeline_run(self, run).await
    }

    async fn get_latest_pipeline_run(
        &self,
        pipeline_name: &str,
        dataset_id: Uuid,
    ) -> Result<Option<PipelineRun>, DatabaseError> {
        pipeline_runs::get_latest_pipeline_run(self, pipeline_name, dataset_id).await
    }
}
