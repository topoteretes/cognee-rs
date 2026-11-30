//! The graph side of the `distill_sessions` stage's session summaries
//! (`session_summary_v1`): [`cognee_session::SessionSummaryPublisher`] over
//! the run's add pipeline, cognify and [`crate::api::update`].
//!
//! The summary logic itself (evidence, fingerprint, state row, retry rules)
//! lives in [`cognee_session::publish_session_summary`]; this adapter only
//! adds, cognifies and replaces the one summary document of a session in the
//! run's dataset, as Python's `_add_summary` / `cognify` / `_replace_summary`
//! do.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use cognee_cognify::CognifyConfig;
use cognee_core::{CpuPool, DatasetLocks};
use cognee_database::{DeleteDb, PipelineRunRepository, RelationalDb};
use cognee_delete::DeleteService;
use cognee_embedding::EmbeddingEngine;
use cognee_graph::GraphDBTrait;
use cognee_ingestion::{AddParams, AddPipeline};
use cognee_llm::Llm;
use cognee_models::{Data, DataInput};
use cognee_ontology::OntologyResolver;
use cognee_session::{SessionSummaryPublisher, SummaryPublishError, SummaryReplace};
use cognee_storage::StorageTrait;
use cognee_vector::VectorDB;
use uuid::Uuid;

use crate::api::error::ApiError;

/// Publishes summary documents into one dataset.
pub(crate) struct DatasetSummaryPublisher<'a> {
    pub dataset_id: Uuid,
    pub dataset_name: String,
    pub owner_id: Uuid,
    pub tenant_id: Option<Uuid>,
    pub add_pipeline: &'a AddPipeline,
    pub database: Arc<dyn RelationalDb>,
    pub llm: Arc<dyn Llm>,
    pub storage: Arc<dyn StorageTrait>,
    pub graph_db: Arc<dyn GraphDBTrait>,
    pub vector_db: Arc<dyn VectorDB>,
    pub embedding_engine: Arc<dyn EmbeddingEngine>,
    pub ontology_resolver: Arc<dyn OntologyResolver>,
    pub thread_pool: Arc<dyn CpuPool>,
    pub cognify_config: &'a CognifyConfig,
    /// The registry the improve run holds its dataset in: the replacement's
    /// delete re-enters that hold instead of waiting on it.
    pub dataset_locks: Arc<DatasetLocks>,
    /// The rows [`Self::add`] stored, for [`Self::cognify`].
    pub added: Mutex<Vec<Data>>,
}

#[async_trait]
impl SessionSummaryPublisher for DatasetSummaryPublisher<'_> {
    async fn add(
        &self,
        document: String,
        node_set: Vec<String>,
    ) -> Result<Uuid, SummaryPublishError> {
        let params = AddParams {
            node_set: Some(node_set),
            dataset_id: Some(self.dataset_id),
            ..Default::default()
        };
        let rows = self
            .add_pipeline
            .add_with_params(
                vec![DataInput::Text(document)],
                &self.dataset_name,
                self.owner_id,
                self.tenant_id,
                &params,
            )
            .await
            .map_err(|e| SummaryPublishError::new(format!("session summary add failed: {e}")))?;
        let [row] = rows.as_slice() else {
            return Err(SummaryPublishError::new(format!(
                "Session summary add() stored {} documents, expected 1",
                rows.len()
            )));
        };
        let id = row.id;
        *self
            .added
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = rows;
        Ok(id)
    }

    async fn cognify(&self) -> Result<(), SummaryPublishError> {
        let rows = std::mem::take(
            &mut *self
                .added
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        cognee_cognify::tasks::cognify(
            rows,
            self.dataset_id,
            Some(self.owner_id),
            None,
            self.tenant_id,
            Arc::clone(&self.llm),
            Arc::clone(&self.storage),
            Arc::clone(&self.graph_db),
            Arc::clone(&self.vector_db),
            Arc::clone(&self.embedding_engine),
            Arc::clone(&self.database),
            Arc::clone(&self.database).pipeline_runs(),
            Arc::clone(&self.thread_pool),
            Arc::clone(&self.ontology_resolver),
            self.cognify_config,
        )
        .await
        .map(|_| ())
        .map_err(|e| SummaryPublishError {
            budget_exhausted: e.is_budget_exhausted(),
            message: format!("session summary cognify failed: {e}"),
        })
    }

    /// Python's `update(data_id=..., data=document)`: no node set, so the
    /// stored one is kept (the add's PATCH rule).
    async fn replace(
        &self,
        data_id: Uuid,
        document: String,
    ) -> Result<SummaryReplace, SummaryPublishError> {
        let pipeline_runs: Arc<dyn PipelineRunRepository> =
            Arc::clone(&self.database).pipeline_runs();
        let delete_service = DeleteService::new(
            Arc::clone(&self.storage),
            Arc::clone(&self.database) as Arc<dyn DeleteDb>,
        )
        .with_graph_db(Arc::clone(&self.graph_db))
        .with_vector_db(Arc::clone(&self.vector_db))
        .with_pipeline_run_repo(pipeline_runs)
        .with_dataset_locks(Arc::clone(&self.dataset_locks));
        let updated = crate::api::update::update(
            data_id,
            vec![DataInput::Text(document)],
            self.dataset_id,
            &self.dataset_name,
            self.owner_id,
            self.tenant_id,
            None,
            None,
            // Python's `update()` default.
            true,
            None,
            &delete_service,
            self.add_pipeline,
            Arc::clone(&self.llm),
            Arc::clone(&self.storage),
            Arc::clone(&self.graph_db),
            Arc::clone(&self.vector_db),
            Arc::clone(&self.embedding_engine),
            Some(Arc::clone(&self.database)),
            Arc::clone(&self.ontology_resolver),
            self.cognify_config,
        )
        .await;
        match updated {
            Ok(_) => Ok(SummaryReplace::Replaced),
            Err(ApiError::UpdateTargetNotFound { .. }) => Ok(SummaryReplace::NotFound),
            Err(e) => Err(SummaryPublishError::new(format!(
                "Session summary update failed: {e}"
            ))),
        }
    }
}
