#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code — panics are acceptable failures"
)]
//! SDK-2010. A background improve on a dataset shared with the caller, whose
//! `write` grant lives only in the run's own ACL store
//! ([`OwnedImproveParams::acl_db`]) and not on its add pipeline, replaces the
//! session summary in place: the summary's `update()` re-checks `write`
//! through the store the run was authorized with, as Python's
//! `update(user=...)` does through `get_authorized_dataset(user, dataset_id,
//! "write")` (topoteretes/cognee@351fc3274
//! cognee/api/v1/update/update.py:266-270). The pending background count is
//! process-global, so this file holds one test.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use cognee::api::ApiError;
use cognee::api::improve::{
    ImproveConfig, ImproveResult, OwnedImproveParams, improve_in_background_then,
};
use cognee_cognify::CognifyConfig;
use cognee_database::{AclDb, IngestDb, RelationalDb, connect, initialize};
use cognee_embedding::MockEmbeddingEngine;
use cognee_graph::MockGraphDB;
use cognee_ingestion::AddPipeline;
use cognee_llm::{GenerationOptions, GenerationResponse, LlmError, Message};
use cognee_models::Dataset;
use cognee_ontology::NoOpOntologyResolver;
use cognee_session::{FsSessionStore, SessionManager, SessionStore};
use cognee_storage::{LocalStorage, StorageTrait};
use cognee_test_utils::MockAclDb;
use cognee_vector::MockVectorDB;
use serde_json::Value;
use tempfile::TempDir;
use uuid::Uuid;

/// Answers by the request's JSON schema: a session summary, no lessons, and
/// an empty graph for cognify.
struct SchemaLlm;

#[async_trait]
impl cognee_llm::Llm for SchemaLlm {
    async fn generate(
        &self,
        _messages: Vec<Message>,
        _options: Option<GenerationOptions>,
    ) -> Result<GenerationResponse, LlmError> {
        Ok(GenerationResponse {
            content: "ok".to_string(),
            model: "schema".to_string(),
            usage: None,
            finish_reason: Some("stop".to_string()),
        })
    }

    async fn create_structured_output_with_messages_raw(
        &self,
        _messages: Vec<Message>,
        json_schema: &Value,
        _options: Option<GenerationOptions>,
    ) -> Result<Value, LlmError> {
        let schema = json_schema.to_string();
        Ok(if schema.contains("open_items") {
            serde_json::json!({
                "goal": "Learn how TerraScout indexes data",
                "outcome": "TerraScout indexes nightly",
                "decisions": [],
                "open_items": [],
            })
        } else if schema.contains("working_statement") || schema.contains("environment_facts") {
            serde_json::json!({ "lessons": [] })
        } else if schema.contains("summary") {
            serde_json::json!({"summary": "A test summary.", "description": "A test description."})
        } else {
            serde_json::json!({"nodes": [], "edges": []})
        })
    }

    fn model(&self) -> std::borrow::Cow<'_, str> {
        std::borrow::Cow::from("schema")
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_params_only_acl_grant_replaces_the_session_summary_in_a_shared_dataset() {
    let temp = TempDir::new().unwrap();
    let db_path = temp.path().join("cognee.db");
    std::fs::File::create(&db_path).unwrap();
    let db = connect(&format!("sqlite://{}", db_path.display()))
        .await
        .unwrap();
    initialize(&db).await.unwrap();
    let db = Arc::new(db);
    let storage: Arc<dyn StorageTrait> = Arc::new(LocalStorage::new(temp.path().join("storage")));
    storage.initialize().await.unwrap();
    let graph_db = Arc::new(MockGraphDB::new());
    let vector_db = Arc::new(MockVectorDB::new());
    // No ACL store on the pipeline: the grant lives only on the run's params.
    let add_pipeline = Arc::new(
        AddPipeline::new(Arc::clone(&storage), db.clone() as Arc<dyn IngestDb>)
            .with_thread_pool(Arc::new(
                cognee::core::RayonThreadPool::with_default_threads().unwrap(),
            ))
            .with_graph_db(graph_db.clone() as Arc<dyn cognee_graph::GraphDBTrait>)
            .with_vector_db(vector_db.clone() as Arc<dyn cognee_vector::VectorDB>)
            .with_database(db.clone()),
    );
    assert!(add_pipeline.acl_db().is_none());
    let session_store: Arc<dyn SessionStore> =
        Arc::new(FsSessionStore::new(temp.path().join("sessions")));
    let session_manager = Arc::new(SessionManager::new(Arc::clone(&session_store)));

    let owner = Uuid::new_v4();
    let caller = Uuid::new_v4();
    let shared = IngestDb::create_dataset(
        &*db,
        Dataset::new("shared".to_string(), owner, None, Uuid::new_v4()),
    )
    .await
    .unwrap();
    let acl = Arc::new(MockAclDb::new());
    acl.grant_permission(caller, shared.id, "write")
        .await
        .unwrap();

    let session_id = "shared_summary_session";
    let user = caller.to_string();
    let params = || OwnedImproveParams {
        dataset_name: "ignored".to_string(),
        dataset_id: Some(shared.id),
        session_ids: Some(vec![session_id.to_string()]),
        owner_id: caller,
        tenant_id: None,
        feedback_alpha: None,
        config: ImproveConfig::default(),
        personalization: cognee::search::PreferenceConfig::default(),
        auto_feedback: false,
        build_global_context_index: Some(false),
        review_conflicts: Some(false),
        build_truth_subspace: false,
        llm: Arc::new(SchemaLlm),
        storage: Arc::clone(&storage),
        graph_db: graph_db.clone() as Arc<_>,
        vector_db: vector_db.clone() as Arc<_>,
        embedding_engine: Arc::new(MockEmbeddingEngine::new(16)),
        ontology_resolver: Arc::new(NoOpOntologyResolver::new()),
        db: Some(db.clone() as Arc<dyn RelationalDb>),
        session_store: Some(Arc::clone(&session_store)),
        session_manager: Some(Arc::clone(&session_manager)),
        add_pipeline: Some(Arc::clone(&add_pipeline)),
        dataset_locks: None,
        acl_db: Some(acl.clone() as Arc<dyn AclDb>),
        cognify_config: CognifyConfig::default(),
    };
    let run = |p: OwnedImproveParams| async {
        let outcome: Arc<Mutex<Option<Result<ImproveResult, ApiError>>>> =
            Arc::new(Mutex::new(None));
        let sink = Arc::clone(&outcome);
        improve_in_background_then(p, move |r| async move {
            *sink.lock().unwrap() = Some(r);
        })
        .await
        .expect("a granted shared dataset is admitted");
        assert!(cognee::wait_for_background_tasks(Some(std::time::Duration::from_secs(120))).await);
        let r = outcome.lock().unwrap().take().expect("the run reported");
        r.expect("the run finished")
    };
    let summaries = |r: &ImproveResult| {
        let distill = r.stage("distill_sessions").expect("distill_sessions ran");
        (
            distill.counts.get("summaries").copied(),
            distill.counts.get("summaries_failed").copied(),
            format!("{distill:?}"),
        )
    };

    session_store
        .create_qa_entry(
            session_id,
            Some(&user),
            "How does TerraScout index data?",
            "TerraScout indexes nightly.",
            None,
        )
        .await
        .unwrap();
    let r = run(params()).await;
    let (published, failed, dbg) = summaries(&r);
    assert_eq!((published, failed), (Some(1), Some(0)), "{dbg}");

    // A new turn: the summary is replaced in place through `update()`.
    session_store
        .create_qa_entry(
            session_id,
            Some(&user),
            "Does TerraScout index on weekends?",
            "Yes, nightly includes weekends.",
            None,
        )
        .await
        .unwrap();
    let r = run(params()).await;
    let (published, failed, dbg) = summaries(&r);
    assert_eq!(
        (published, failed),
        (Some(1), Some(0)),
        "the params-only write grant admits the replacement: {dbg}"
    );
    let summary_docs = cognee_database::DeleteDb::get_dataset_data(&*db, shared.id)
        .await
        .unwrap()
        .into_iter()
        .filter(|d| format!("{:?}", d.node_set).contains("session_summaries"))
        .count();
    assert_eq!(summary_docs, 1, "one summary document, replaced in place");
}
