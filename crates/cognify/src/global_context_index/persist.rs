//! Writing and deleting index nodes and edges (Python's `persist.py`).

use std::borrow::Cow;
use std::collections::HashMap;

use chrono::Utc;
use cognee_database::{GraphNode, ProvenanceDb, RelationalDb};
use cognee_embedding::EmbeddingEngine;
use cognee_graph::{EdgeData, GraphDBTrait, GraphDBTraitExt};
use cognee_models::{GlobalContextSummary, IndexRefs, index_schema_payload};
use cognee_vector::{VectorDB, VectorPoint};
use serde_json::json;
use uuid::Uuid;

use super::index_data_item_id;
use crate::error::CognifyError;

/// The stores one index build reads and writes, and who it writes as.
pub struct IndexStore<'a> {
    pub graph_db: &'a dyn GraphDBTrait,
    pub vector_db: &'a dyn VectorDB,
    pub embedding_engine: &'a dyn EmbeddingEngine,
    /// Reads the dataset's data items and records the index's ownership rows.
    pub db: &'a dyn RelationalDb,
    pub dataset_id: Uuid,
    pub owner_id: Uuid,
    pub tenant_id: Option<Uuid>,
}

fn vector_error(e: cognee_vector::VectorDBError) -> CognifyError {
    CognifyError::from_vector(e)
}

impl IndexStore<'_> {
    /// The dataset id as the index states it (Python's `str(dataset.id)`).
    pub fn dataset_key(&self) -> String {
        self.dataset_id.to_string()
    }

    /// Delete index nodes and their vectors (`delete_context_index_nodes`).
    /// An id that is not a UUID, or a missing collection, has no vector.
    pub async fn delete_nodes(&self, node_ids: &[String]) -> Result<(), CognifyError> {
        if node_ids.is_empty() {
            return Ok(());
        }
        self.graph_db.delete_nodes(node_ids).await?;
        let point_ids: Vec<Uuid> = node_ids
            .iter()
            .filter_map(|id| Uuid::parse_str(id).ok())
            .collect();
        let (data_type, field) = collection();
        if point_ids.is_empty()
            || !self
                .vector_db
                .has_collection(data_type, field)
                .await
                .map_err(vector_error)?
        {
            return Ok(());
        }
        self.vector_db
            .delete_points(data_type, field, &point_ids)
            .await
            .map_err(vector_error)
    }

    /// Store summaries as graph nodes and embed their text
    /// (`persist_context_summaries`, Python's `add_data_points`).
    ///
    /// The ownership rows go first, keyed to the dataset's index data item,
    /// so deleting the dataset removes the nodes and their vectors.
    pub async fn persist_summaries(
        &self,
        summaries: &[GlobalContextSummary],
    ) -> Result<(), CognifyError> {
        // One write unit under the shared side of the store lock (SDK-1567):
        // a delete of another dataset cannot find a summary unclaimed before
        // its ownership row lands and remove it after its node is written.
        cognee_core::store_lock::shared(self.persist_summaries_unlocked(summaries)).await
    }

    /// [`Self::persist_summaries`], inside its write unit.
    async fn persist_summaries_unlocked(
        &self,
        summaries: &[GlobalContextSummary],
    ) -> Result<(), CognifyError> {
        if summaries.is_empty() {
            return Ok(());
        }
        let data_id = index_data_item_id(self.dataset_id);
        let rows: Vec<GraphNode> = summaries
            .iter()
            .map(|summary| GraphNode {
                id: crate::tasks::provenance_node_id(
                    self.tenant_id,
                    self.owner_id,
                    self.dataset_id,
                    data_id,
                    summary.base.id,
                ),
                slug: summary.base.id,
                user_id: self.owner_id,
                data_id,
                dataset_id: self.dataset_id,
                pipeline_run_id: None,
                label: Some(summary.base.id.to_string()),
                node_type: GlobalContextSummary::TYPE.to_string(),
                indexed_fields: json!(GlobalContextSummary::INDEX_FIELDS),
                attributes: serde_json::to_value(summary).ok(),
                created_at: Utc::now(),
            })
            .collect();
        ProvenanceDb::upsert_provenance_graph(self.db, &rows, &[])
            .await
            .map_err(|e| CognifyError::DatabaseError(e.to_string()))?;

        let refs: Vec<&GlobalContextSummary> = summaries.iter().collect();
        self.graph_db.add_nodes(&refs).await?;

        let (data_type, field) = collection();
        if !self
            .vector_db
            .has_collection(data_type, field)
            .await
            .map_err(vector_error)?
        {
            self.vector_db
                .create_collection(data_type, field, self.embedding_engine.dimension())
                .await
                .map_err(vector_error)?;
        }
        // Python's `index_data_points`: batches of the engine's batch size,
        // `max_concurrent_batches()` of them in flight (SDK-1039 P7).
        let texts: Vec<&str> = summaries.iter().map(|s| s.text.as_str()).collect();
        let mut vectors = cognee_embedding::embed_in_batches(self.embedding_engine, &texts)
            .await
            .map_err(|e| CognifyError::EmbeddingError(e.to_string()))?
            .into_iter();
        for batch in summaries.chunks(self.embedding_engine.batch_size().max(1)) {
            let vectors: Vec<Vec<f32>> = vectors.by_ref().take(batch.len()).collect();
            let points: Vec<VectorPoint> = batch
                .iter()
                .zip(vectors)
                .map(|(summary, vector)| {
                    // Python indexes the summaries through `add_data_points`, so
                    // the payload is an `IndexSchema` row (SDK-1039 P6), whose
                    // `document_id` reference is the document a bucket
                    // summarizes. The payload is exactly that row, with no `is_root`:
                    // the read side drops the root from the nearest buckets
                    // by its id from the graph.
                    let document_id = summary
                        .document_id
                        .as_deref()
                        .and_then(|id| Uuid::parse_str(id).ok());
                    let refs = IndexRefs {
                        document_id,
                        ..IndexRefs::default()
                    };
                    let metadata = index_schema_payload(
                        &summary.base,
                        summary.text.clone(),
                        &refs,
                        Uuid::parse_str(&summary.dataset_id).ok(),
                    );
                    VectorPoint {
                        id: summary.base.id,
                        vector,
                        metadata,
                    }
                })
                .collect();
            self.vector_db
                .index_points(data_type, field, &points)
                .await
                .map_err(vector_error)?;
        }
        Ok(())
    }

    /// Write every kind of index edge in one call
    /// (`persist_context_index_edges`): relationship name → (source, target)
    /// pairs.
    pub async fn persist_edges(
        &self,
        edges_by_relationship: &[(&str, Vec<(String, String)>)],
    ) -> Result<(), CognifyError> {
        let updated_at = Utc::now().format("%Y-%m-%d %H:%M:%S").to_string();
        let edges: Vec<EdgeData> = edges_by_relationship
            .iter()
            .flat_map(|(relationship, pairs)| {
                let updated_at = &updated_at;
                pairs.iter().map(move |(source, target)| {
                    (
                        source.clone(),
                        target.clone(),
                        (*relationship).to_string(),
                        HashMap::from([
                            (Cow::Borrowed("source_node_id"), json!(source)),
                            (Cow::Borrowed("target_node_id"), json!(target)),
                            (Cow::Borrowed("relationship_name"), json!(relationship)),
                            (Cow::Borrowed("updated_at"), json!(updated_at)),
                        ]),
                    )
                })
            })
            .collect();
        if edges.is_empty() {
            return Ok(());
        }
        self.graph_db.add_edges(&edges).await?;
        Ok(())
    }
}

/// `GlobalContextSummary_text` as (data type, field).
fn collection() -> (&'static str, &'static str) {
    (GlobalContextSummary::TYPE, "text")
}
