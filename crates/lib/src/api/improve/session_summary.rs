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
use cognee_database::{AclDb, DeleteDb, PipelineRunRepository, RelationalDb};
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
    /// The ACL store the run's dataset was authorized through (the caller's
    /// [`OwnedImproveParams::acl_db`](super::OwnedImproveParams::acl_db),
    /// else the add pipeline's): [`Self::replace`] re-checks `write` through
    /// it. `None` falls back to the ownership gate.
    pub acl_db: Option<Arc<dyn AclDb>>,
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
            // Re-check `write` through the ACL store the run authorized its
            // dataset with, as Python's `update(user=...)` does through
            // `get_authorized_dataset(user, dataset_id, "write")`
            // (topoteretes/cognee@351fc3274 cognee/api/v1/update/update.py:266-270).
            // Passing none would fall back to the ownership gate and refuse a
            // dataset shared with the caller.
            self.acl_db.as_deref(),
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

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code — panics are acceptable failures"
)]
mod tests {
    use super::*;
    use cognee_database::{AclDb, DatabaseConnection, IngestDb, connect, initialize};
    use cognee_ingestion::AddParams;
    use cognee_models::Dataset;
    use cognee_test_utils::MockAclDb;

    /// A dataset owned by `owner`, holding one document, and the stores
    /// around it.
    struct Fixture {
        db: Arc<DatabaseConnection>,
        storage: Arc<dyn StorageTrait>,
        graph_db: Arc<dyn GraphDBTrait>,
        vector_db: Arc<dyn VectorDB>,
        cognify_config: CognifyConfig,
        dataset_id: Uuid,
        data_id: Uuid,
    }

    impl Fixture {
        async fn new(owner: Uuid) -> Self {
            let db = Arc::new(connect("sqlite::memory:").await.unwrap());
            initialize(&db).await.unwrap();
            let dataset = IngestDb::create_dataset(
                db.as_ref(),
                Dataset::new(
                    "x".into(),
                    owner,
                    None,
                    cognee_ingestion::generate_dataset_id("x", owner, None),
                ),
            )
            .await
            .unwrap();
            let storage: Arc<dyn StorageTrait> = Arc::new(cognee_storage::MockStorage::new());
            let graph_db: Arc<dyn GraphDBTrait> = Arc::new(cognee_graph::MockGraphDB::new());
            let vector_db: Arc<dyn VectorDB> = Arc::new(cognee_vector::MockVectorDB::new());
            let mut fx = Self {
                db,
                storage,
                graph_db,
                vector_db,
                cognify_config: CognifyConfig::default(),
                dataset_id: dataset.id,
                data_id: Uuid::nil(),
            };
            let params = AddParams {
                dataset_id: Some(fx.dataset_id),
                ..AddParams::default()
            };
            let added = fx
                .pipeline(None)
                .add_with_params(
                    vec![DataInput::Text("the old session summary".into())],
                    "x",
                    owner,
                    None,
                    &params,
                )
                .await
                .unwrap();
            fx.data_id = added[0].id;
            fx
        }

        fn pipeline(&self, acl: Option<Arc<dyn AclDb>>) -> AddPipeline {
            let pipeline = AddPipeline::new(
                Arc::clone(&self.storage),
                self.db.clone() as Arc<dyn cognee_database::IngestDb>,
            )
            .with_thread_pool(Arc::new(
                cognee_core::RayonThreadPool::with_default_threads().unwrap(),
            ))
            .with_graph_db(Arc::clone(&self.graph_db))
            .with_vector_db(Arc::clone(&self.vector_db))
            .with_database(self.db.clone());
            match acl {
                Some(acl) => pipeline.with_acl_db(acl),
                None => pipeline,
            }
        }

        /// The publisher the improve run builds, acting as `caller`, with
        /// the run's resolved ACL store `acl`.
        fn publisher<'a>(
            &'a self,
            caller: Uuid,
            pipeline: &'a AddPipeline,
            acl: Option<Arc<dyn AclDb>>,
        ) -> DatasetSummaryPublisher<'a> {
            DatasetSummaryPublisher {
                dataset_id: self.dataset_id,
                dataset_name: "x".into(),
                owner_id: caller,
                tenant_id: None,
                add_pipeline: pipeline,
                database: self.db.clone() as Arc<dyn RelationalDb>,
                llm: Arc::new(
                    cognee_test_utils::MockLlm::empty()
                        .with_summary_response(r#"{"summary":"s","description":"d"}"#.to_string()),
                ),
                storage: Arc::clone(&self.storage),
                graph_db: Arc::clone(&self.graph_db),
                vector_db: Arc::clone(&self.vector_db),
                embedding_engine: Arc::new(cognee_embedding::MockEmbeddingEngine::new(8)),
                ontology_resolver: Arc::new(cognee_ontology::NoOpOntologyResolver),
                thread_pool: Arc::new(
                    cognee_core::RayonThreadPool::with_default_threads().unwrap(),
                ),
                cognify_config: &self.cognify_config,
                dataset_locks: Arc::new(DatasetLocks::default()),
                acl_db: acl,
                added: Mutex::new(Vec::new()),
            }
        }

        async fn content_hash(&self) -> String {
            IngestDb::get_data(self.db.as_ref(), self.data_id)
                .await
                .unwrap()
                .expect("the summary row")
                .content_hash
        }
    }

    /// SDK-2010. An improve run on a dataset shared with the caller (another
    /// owner's, with `write` granted through the run's ACL store) replaces
    /// the session summary in place, as Python's `update(user=...)` admits a
    /// `write` grant (topoteretes/cognee@351fc3274
    /// cognee/api/v1/update/update.py:266-270). The store is the run's
    /// resolved one, not the add pipeline's: here only the run holds it.
    /// Without an ACL store the ownership gate stands: the foreign dataset is
    /// refused and the row is untouched.
    #[tokio::test]
    async fn a_shared_dataset_is_replaced_through_the_runs_acl() {
        let owner = Uuid::new_v4();
        let caller = Uuid::new_v4();
        let fx = Fixture::new(owner).await;
        let hash_before = fx.content_hash().await;

        let no_acl = fx.pipeline(None);
        let err = fx
            .publisher(caller, &no_acl, None)
            .replace(fx.data_id, "BETANEW from a stranger".into())
            .await
            .expect_err("no ACL and a foreign dataset is refused");
        assert!(
            err.message.to_lowercase().contains("permission denied"),
            "got {}",
            err.message
        );
        assert_eq!(fx.content_hash().await, hash_before, "the row is untouched");

        let acl = Arc::new(MockAclDb::new());
        acl.grant_permission(caller, fx.dataset_id, "write")
            .await
            .unwrap();
        // The pipeline carries no store; only the run's resolved ACL does.
        let replaced = fx
            .publisher(caller, &no_acl, Some(acl as Arc<dyn AclDb>))
            .replace(fx.data_id, "BETANEW the shared summary".into())
            .await
            .expect("a write grant admits the replacement");
        assert!(matches!(replaced, SummaryReplace::Replaced));
        assert_ne!(fx.content_hash().await, hash_before, "the summary changed");
    }
}
