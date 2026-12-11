//! `improve(run_in_background=True)`: resolve and validate in the caller,
//! then run the stages as a process-wide background task.
//!
//! Python's `improve()` resolves its inputs (`_resolve_inputs`,
//! `cognee/api/v1/improve/improve.py`) before it detaches the run: the
//! dataset goes through the write-level resolver `remember`/`memify` use — a
//! name resolves to the caller's dataset or creates it, a UUID naming no
//! dataset or one the caller may not write raises — and the configuration
//! and `feedback_alpha` are validated. Only then is the run handed to the
//! background, so every error a caller can fix reaches the caller.
//! [`improve_in_background`] does the same and returns the `running`
//! [`ImproveResult`]; callers wait for the run with
//! [`wait_for_background_tasks`](crate::background_tasks::wait_for_background_tasks).

use std::future::Future;
use std::sync::Arc;

use cognee_cognify::CognifyConfig;
use cognee_core::DatasetLocks;
use cognee_database::{AclDb, RelationalDb};
use cognee_embedding::EmbeddingEngine;
use cognee_graph::GraphDBTrait;
use cognee_ingestion::AddPipeline;
use cognee_llm::Llm;
use cognee_models::Dataset;
use cognee_ontology::OntologyResolver;
use cognee_session::{SessionManager, SessionStore};
use cognee_storage::StorageTrait;
use cognee_vector::VectorDB;
use tracing::{info, warn};
use uuid::Uuid;

use super::{
    ImproveConfig, ImproveParams, ImproveResult, improve_with_acl, validate_feedback_alpha,
};
use crate::api::dataset_access::WriteAccess;
use crate::api::error::ApiError;

/// The owned counterpart of [`ImproveParams`], for [`improve_in_background`]:
/// the spawned run outlives the caller, so it owns what [`ImproveParams`]
/// borrows (the add pipeline and the cognify configuration). The fields mean
/// what they mean on [`ImproveParams`]; there is no `run_in_background`, the
/// run is always reported as a background one.
pub struct OwnedImproveParams {
    /// Dataset name; resolved, or created for the caller, when `dataset_id`
    /// is `None`.
    pub dataset_name: String,
    /// A dataset id to target. It must exist and the caller must be allowed
    /// to write it.
    pub dataset_id: Option<Uuid>,
    pub session_ids: Option<Vec<String>>,
    pub owner_id: Uuid,
    pub tenant_id: Option<Uuid>,
    pub feedback_alpha: Option<f64>,
    pub config: ImproveConfig,
    pub personalization: cognee_search::PreferenceConfig,
    pub auto_feedback: bool,
    pub build_global_context_index: Option<bool>,
    pub review_conflicts: Option<bool>,
    pub build_truth_subspace: bool,
    pub llm: Arc<dyn Llm>,
    pub storage: Arc<dyn StorageTrait>,
    pub graph_db: Arc<dyn GraphDBTrait>,
    pub vector_db: Arc<dyn VectorDB>,
    pub embedding_engine: Arc<dyn EmbeddingEngine>,
    pub ontology_resolver: Arc<dyn OntologyResolver>,
    /// Metadata DB connection. Required: the dataset is resolved before the
    /// run is dispatched.
    pub db: Option<Arc<dyn RelationalDb>>,
    pub session_store: Option<Arc<dyn SessionStore>>,
    pub session_manager: Option<Arc<SessionManager>>,
    /// Also supplies the parent user a created dataset is granted to
    /// ([`AddPipeline::with_parent_user`]).
    pub add_pipeline: Option<Arc<AddPipeline>>,
    pub dataset_locks: Option<Arc<DatasetLocks>>,
    /// The ACL store the dataset is authorized (`write`) and a created one
    /// granted through. `None` uses the add pipeline's
    /// ([`AddPipeline::acl_db`]); with neither, ownership stands in for the
    /// grant: a dataset id must name one of the owner's datasets in
    /// `tenant_id`. The session summary's in-place update re-checks `write`
    /// through the same resolved store.
    pub acl_db: Option<Arc<dyn AclDb>>,
    pub cognify_config: CognifyConfig,
}

impl OwnedImproveParams {
    /// The borrowed [`ImproveParams`] of this run.
    pub fn as_params(&self, run_in_background: bool) -> ImproveParams<'_> {
        ImproveParams {
            dataset_name: self.dataset_name.clone(),
            dataset_id: self.dataset_id,
            session_ids: self.session_ids.clone(),
            owner_id: self.owner_id,
            tenant_id: self.tenant_id,
            feedback_alpha: self.feedback_alpha,
            config: self.config.clone(),
            personalization: self.personalization,
            auto_feedback: self.auto_feedback,
            build_global_context_index: self.build_global_context_index,
            review_conflicts: self.review_conflicts,
            build_truth_subspace: self.build_truth_subspace,
            run_in_background,
            llm: Arc::clone(&self.llm),
            storage: Arc::clone(&self.storage),
            graph_db: Arc::clone(&self.graph_db),
            vector_db: Arc::clone(&self.vector_db),
            embedding_engine: Arc::clone(&self.embedding_engine),
            ontology_resolver: Arc::clone(&self.ontology_resolver),
            db: self.db.clone(),
            session_store: self.session_store.clone(),
            session_manager: self.session_manager.clone(),
            add_pipeline: self.add_pipeline.as_deref(),
            dataset_locks: self.dataset_locks.clone(),
            cognify_config: &self.cognify_config,
        }
    }

    fn acl(&self) -> Option<Arc<dyn AclDb>> {
        self.acl_db.clone().or_else(|| {
            self.add_pipeline
                .as_ref()
                .and_then(|pipeline| pipeline.acl_db().cloned())
        })
    }

    fn locks(&self) -> Arc<DatasetLocks> {
        self.dataset_locks
            .clone()
            .or_else(|| {
                self.add_pipeline
                    .as_ref()
                    .and_then(|pipeline| pipeline.dataset_locks().cloned())
            })
            .unwrap_or_else(DatasetLocks::global)
    }

    /// The agent caller's parent user, granted on a dataset the run creates:
    /// the add pipeline's ([`AddPipeline::with_parent_user`]), so the dataset
    /// resolved here and the ones the stages' `add` calls create are granted
    /// alike.
    fn parent_user(&self) -> Option<Uuid> {
        self.add_pipeline
            .as_ref()
            .and_then(|pipeline| pipeline.parent_user())
    }
}

/// Start an improve run in the background (Python's
/// `improve(run_in_background=True)`) and return its `running` result.
///
/// Before anything is spawned the configuration and `feedback_alpha` are
/// validated ([`ApiError::InvalidArgument`]) and the dataset is resolved: a
/// `dataset_id` that names no dataset is [`ApiError::InvalidArgument`], one
/// the caller may not write [`ApiError::PermissionDenied`]; a name resolves
/// to the caller's dataset or creates it (granting the owner, with an ACL).
/// The returned result carries the resolved dataset id and name. The run's
/// own outcome, a fatal-stage abort included, is logged; wait for it with
/// [`wait_for_background_tasks`](crate::background_tasks::wait_for_background_tasks).
pub async fn improve_in_background(params: OwnedImproveParams) -> Result<ImproveResult, ApiError> {
    improve_in_background_then(params, |_| async {}).await
}

/// [`improve_in_background`], then `then` with the run's outcome, inside the
/// same background task (a host's post-run work, e.g. a graph checkpoint, is
/// awaited by the same drain as the run).
pub async fn improve_in_background_then<F, Fut>(
    mut params: OwnedImproveParams,
    then: F,
) -> Result<ImproveResult, ApiError>
where
    F: FnOnce(Result<ImproveResult, ApiError>) -> Fut + Send + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    params
        .config
        .validate()
        .map_err(|e| ApiError::InvalidArgument(e.to_string()))?;
    validate_feedback_alpha(
        params
            .feedback_alpha
            .unwrap_or(params.config.feedback_alpha),
    )
    .map_err(|e| ApiError::InvalidArgument(e.to_string()))?;

    let dataset = resolve_dataset(&params).await?;
    params.dataset_id = Some(dataset.id);
    params.dataset_name = dataset.name;

    let session_ids: Vec<String> = params
        .session_ids
        .iter()
        .flatten()
        .filter(|id| !id.is_empty())
        .cloned()
        .collect();
    let running = ImproveResult::running_in_background(
        params.dataset_id,
        params.dataset_name.clone(),
        session_ids,
    );

    crate::background_tasks::spawn_background_task(async move {
        // The store the dataset was just authorized through also gates the
        // session summary's in-place update.
        let acl = params.acl();
        let outcome = improve_with_acl(params.as_params(true), acl).await;
        match &outcome {
            Ok(result) => info!(
                dataset = %params.dataset_name,
                status = result.status().as_str(),
                stages = %result.stage_summary(),
                "background improve finished"
            ),
            // A fatal-stage abort (`ApiError::ImproveAborted`) included.
            Err(e) => warn!(dataset = %params.dataset_name, "background improve failed: {e}"),
        }
        then(outcome).await;
    });
    Ok(running)
}

/// The write-level dataset resolution of Python's
/// `resolve_authorized_user_datasets`, for the one dataset of a run.
async fn resolve_dataset(params: &OwnedImproveParams) -> Result<Dataset, ApiError> {
    let db = params.db.as_ref().ok_or_else(|| {
        ApiError::InvalidArgument(
            "a background improve needs the relational database to resolve its dataset".to_string(),
        )
    })?;
    let acl = params.acl();
    let locks = params.locks();
    let access = WriteAccess {
        db: db.as_ref(),
        acl: acl.as_deref(),
        locks: &locks,
        owner_id: params.owner_id,
        tenant_id: params.tenant_id,
        parent_user_id: params.parent_user(),
        internal: ApiError::Improve,
    };
    match params.dataset_id {
        Some(id) => {
            access
                .by_id(id, |id| {
                    ApiError::InvalidArgument(format!("dataset '{id}' not found"))
                })
                .await
        }
        None => access.by_name_or_create(&params.dataset_name).await,
    }
}
