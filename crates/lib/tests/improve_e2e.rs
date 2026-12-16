#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code — panics are acceptable failures"
)]
//! End-to-end tests for the `improve()` orchestrator.
//!
//! Each run reports one `StageResult` per registry stage, in Python's order;
//! these tests assert the per-stage status/reason lists for the gate paths
//! (sessions, opt-ins, backend capabilities, a missing LLM) and the failure
//! rules (fatal abort, budget exhaustion), using mock
//! storage/graph/vector/embedding/LLM backends.

use std::sync::Arc;

use async_trait::async_trait;
use cognee::api::ApiError;
use cognee::api::improve::{
    DEFAULT_STAGES, ImproveConfig, ImproveParams, ImproveResult, ImproveStatus,
    REASON_ABORTED_BY_FATAL_STAGE, REASON_AUTO_FEEDBACK_DISABLED, REASON_BACKEND_UNSUPPORTED,
    REASON_BUDGET_EXHAUSTED, REASON_DISABLED_BY_CONFIG, REASON_EDGE_EVIDENCE_DISABLED,
    REASON_NO_CHANGES, REASON_NO_LLM_CONFIGURED, REASON_NO_NEW_SESSION_ENTRIES,
    REASON_NO_NEW_TRACE_STEPS, REASON_NO_SESSION_IDS, REASON_NO_WRITES_SINCE_LAST_IMPROVE,
    REASON_NOT_PORTED, REASON_OPT_IN_DISABLED, REASON_PERSONALIZATION_DISABLED, REASON_TURNED_OFF,
    StageKind, StageResult, StageStatus, TRUTH_SUBSPACE_STAGE, improve, stage_watermark_key,
};
use cognee::api::improve::{IMPROVE_PIPELINE_NAME, IMPROVE_WRITE_PIPELINE_NAME};
use cognee::models::Dataset;
use cognee_cognify::CognifyConfig;
use cognee_core::DatasetLocks;
use cognee_database::{
    DatabaseConnection, IngestDb, RelationalDb, StampedRun, connect, initialize,
};
// A `pipeline_runs` row's status as the table stores it.
use cognee_database::entities::pipeline_run::PipelineRunStatus as RowStatus;
use cognee_embedding::MockEmbeddingEngine;
use cognee_graph::{GraphDBTrait, MockGraphDB};
use cognee_ingestion::AddPipeline;
use cognee_llm::{GenerationOptions, GenerationResponse, LlmError, Message};
use cognee_ontology::{NoOpOntologyResolver, OntologyResolver};
use cognee_session::{FsSessionStore, SessionManager, SessionStore};
use cognee_storage::{LocalStorage, StorageTrait};
use cognee_test_utils::MockLlm;
use cognee_vector::MockVectorDB;
use serde_json::Value;
use tempfile::TempDir;
use uuid::Uuid;

/// In-test LLM double that dispatches on the request's JSON schema instead of a
/// FIFO queue, so the full distill → publish → **cognify** path completes
/// deterministically under the mock backends. Cloned verbatim from the pattern
/// in `crates/cognify/tests/memify_distill_sessions.rs`: the curator proposes
/// one lesson, the writer accepts it, the summarizer returns a summary, and
/// graph extraction returns an empty graph. The queue-based [`MockLlm`] cannot
/// satisfy cognify's summary call in a fixed position, so it can only be used
/// where cognify is *expected* to fail open — the distill opt-in test needs the
/// end-to-end publish to succeed, hence this schema dispatcher.
#[derive(Clone)]
struct SchemaDispatchLlm {
    /// Statement the writer emits when it accepts (must be non-empty to publish).
    accepted_statement: String,
    /// The curator answers HTTP 402 (an exhausted LLM budget) instead.
    curator_out_of_budget: bool,
    /// The agent-context extraction call fails instead of proposing a lesson.
    agent_lessons_fail: bool,
}

#[async_trait]
impl cognee_llm::Llm for SchemaDispatchLlm {
    async fn generate(
        &self,
        _messages: Vec<Message>,
        _options: Option<GenerationOptions>,
    ) -> Result<GenerationResponse, LlmError> {
        Ok(GenerationResponse {
            content: "ok".to_string(),
            model: "schema-dispatch".to_string(),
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
        if schema.contains("environment_facts") {
            // Agent-context extraction (`AgentContextExtraction`).
            if self.agent_lessons_fail {
                return Err(LlmError::ApiError("extraction down".to_string()));
            }
            Ok(serde_json::json!({
                "lessons": [{"section": "tool_rules", "content": "Run the indexer before searching.", "confidence": 0.9}]
            }))
        } else if schema.contains("open_items") {
            // Session summary (`SessionSummary`, `session_summary_v1`).
            Ok(serde_json::json!({
                "goal": "Learn how TerraScout indexes data",
                "outcome": "TerraScout indexes nightly",
                "decisions": [],
                "open_items": [],
            }))
        } else if schema.contains("why_learned") {
            // Writer/rejecter (`WrittenLesson`) → accept + write.
            Ok(serde_json::json!({
                "accept": true,
                "statement": self.accepted_statement,
                "entities": ["TerraScout"],
                "why_learned": "learned while asking how indexing works",
            }))
        } else if schema.contains("working_statement") && self.curator_out_of_budget {
            Err(LlmError::PaymentRequired(
                "credit balance too low".to_string(),
            ))
        } else if schema.contains("working_statement") {
            // Curator (`CuratorBatchOutput`) → one proposed lesson.
            Ok(serde_json::json!({
                "lessons": [{"working_statement": "TerraScout indexes nightly.", "member_entry_ids": []}]
            }))
        } else if schema.contains("summary") {
            // Cognify summarization (`SummarizedContent`).
            Ok(
                serde_json::json!({"summary": "A test summary.", "description": "A test description."}),
            )
        } else {
            // Cognify graph extraction → empty graph.
            Ok(serde_json::json!({"nodes": [], "edges": []}))
        }
    }

    fn model(&self) -> std::borrow::Cow<'_, str> {
        std::borrow::Cow::from("schema-dispatch")
    }
}

// A run claims its sessions in a process-wide registry keyed by owner and
// session id; owners are random, so runs of different tests never queue.
struct Harness {
    _temp: TempDir,
    _sess_dir: TempDir,
    db: Arc<DatabaseConnection>,
    storage: Arc<dyn StorageTrait>,
    add_pipeline: AddPipeline,
    graph_db: Arc<MockGraphDB>,
    vector_db: Arc<MockVectorDB>,
    embedding_engine: Arc<MockEmbeddingEngine>,
    ontology: Arc<dyn OntologyResolver>,
    session_store: Arc<dyn SessionStore>,
    session_manager: Arc<SessionManager>,
}

async fn make_harness() -> Harness {
    let temp = TempDir::new().unwrap();
    let sess_dir = TempDir::new().unwrap();
    let db_path = temp.path().join("cognee.db");
    std::fs::File::create(&db_path).unwrap();
    let url = format!("sqlite://{}", db_path.display());
    let db = connect(&url).await.unwrap();
    initialize(&db).await.unwrap();
    let db = Arc::new(db);
    let storage: Arc<dyn StorageTrait> = Arc::new(LocalStorage::new(temp.path().join("storage")));
    storage.initialize().await.unwrap();

    let ingest_db: Arc<dyn IngestDb> = db.clone();
    let graph_db = Arc::new(MockGraphDB::new());
    let vector_db = Arc::new(MockVectorDB::new());
    let add_pipeline = AddPipeline::new(Arc::clone(&storage), ingest_db)
        .with_thread_pool(Arc::new(
            cognee::core::RayonThreadPool::with_default_threads().unwrap(),
        ))
        .with_graph_db(graph_db.clone() as Arc<dyn cognee_graph::GraphDBTrait>)
        .with_vector_db(vector_db.clone() as Arc<dyn cognee_vector::VectorDB>)
        .with_database(db.clone());
    let embedding_engine = Arc::new(MockEmbeddingEngine::new(16));
    let ontology: Arc<dyn OntologyResolver> = Arc::new(NoOpOntologyResolver::new());

    let session_store: Arc<dyn SessionStore> = Arc::new(FsSessionStore::new(sess_dir.path()));
    let session_manager = Arc::new(SessionManager::new(Arc::clone(&session_store)));

    Harness {
        _temp: temp,
        _sess_dir: sess_dir,
        db,
        storage,
        add_pipeline,
        graph_db,
        vector_db,
        embedding_engine,
        ontology,
        session_store,
        session_manager,
    }
}

/// The parameters of a run against the harness: every backend present, no
/// opt-ins. Tests override what they exercise.
fn params<'a>(
    h: &'a Harness,
    config: &'a CognifyConfig,
    dataset_name: &str,
    session_ids: Option<Vec<String>>,
    llm: Arc<dyn cognee_llm::Llm>,
) -> ImproveParams<'a> {
    ImproveParams {
        dataset_name: dataset_name.to_string(),
        dataset_id: None,
        session_ids,
        owner_id: Uuid::new_v4(),
        tenant_id: None,
        feedback_alpha: None,
        config: cognee::api::ImproveConfig::default(),
        personalization: cognee::search::PreferenceConfig::default(),
        auto_feedback: false,
        llm,
        storage: Arc::clone(&h.storage),
        graph_db: h.graph_db.clone() as Arc<_>,
        vector_db: h.vector_db.clone() as Arc<_>,
        embedding_engine: h.embedding_engine.clone() as Arc<_>,
        ontology_resolver: Arc::clone(&h.ontology),
        db: Some(h.db.clone()),
        session_store: Some(Arc::clone(&h.session_store)),
        session_manager: Some(Arc::clone(&h.session_manager)),
        add_pipeline: Some(&h.add_pipeline),
        dataset_locks: None,
        cognify_config: config,
        build_global_context_index: Some(false),
        review_conflicts: Some(false),
        build_truth_subspace: false,
        run_in_background: false,
    }
}

fn mock_llm() -> Arc<dyn cognee_llm::Llm> {
    Arc::new(MockLlm::empty())
}

fn schema_llm(curator_out_of_budget: bool) -> Arc<dyn cognee_llm::Llm> {
    Arc::new(SchemaDispatchLlm {
        accepted_statement: "TerraScout indexes data nightly.".to_string(),
        curator_out_of_budget,
        agent_lessons_fail: false,
    })
}

/// `(stage, status, reason)` per recorded stage.
fn statuses(r: &ImproveResult) -> Vec<(&str, StageStatus, Option<&str>)> {
    r.stages
        .iter()
        .map(|s| (s.stage.as_str(), s.status, s.reason.as_deref()))
        .collect()
}

fn stage<'r>(r: &'r ImproveResult, name: &str) -> &'r StageResult {
    r.stage(name)
        .unwrap_or_else(|| panic!("no {name} stage in {:?}", r.stages))
}

async fn seed_qa(h: &Harness, owner: Uuid, session_id: &str) {
    h.session_store
        .create_qa_entry(
            session_id,
            Some(&owner.to_string()),
            "How does TerraScout index data?",
            "TerraScout indexes nightly.",
            None,
        )
        .await
        .unwrap();
}

async fn create_dataset(h: &Harness, name: &str, owner: Uuid) -> Uuid {
    let id = Uuid::new_v4();
    IngestDb::create_dataset(&*h.db, Dataset::new(name.to_string(), owner, None, id))
        .await
        .unwrap();
    id
}

/// Without session ids every session-fed stage is skipped with
/// `no_session_ids` and, with both turned off, the two graph stages with
/// `turned_off`: the run is `skipped` (Python `test_improve_router`
/// all-skipped case).
#[tokio::test]
async fn improve_without_sessions_skips_every_stage() {
    let h = make_harness().await;
    let config = CognifyConfig::default();
    let r = improve(params(&h, &config, "ds_none", None, mock_llm()))
        .await
        .unwrap();

    let expected: Vec<(&str, StageStatus, Option<&str>)> = DEFAULT_STAGES
        .iter()
        .map(|s| {
            let reason = if s.needs_sessions() {
                REASON_NO_SESSION_IDS
            } else {
                REASON_TURNED_OFF
            };
            (s.name(), StageStatus::Skipped, Some(reason))
        })
        .collect();
    assert_eq!(statuses(&r), expected);
    assert!(
        r.stages
            .iter()
            .all(|s| s.duration_ms == 0 && s.run.is_none())
    );
    assert_eq!(r.status(), ImproveStatus::Skipped);
    assert!(r.finished && !r.background);
    assert_eq!(r.dataset_name, "ds_none");
    assert!(r.session_ids.is_empty());
    assert_eq!(r.dataset_id, None, "no stage created the dataset");
}

/// With a session that has no Q&A, every session stage reports what it did:
/// nothing to persist, no trace steps, no lessons. The not-yet-ported stages
/// are skipped with their reasons.
#[tokio::test]
async fn improve_with_an_empty_session_reports_every_stage() {
    let h = make_harness().await;
    let config = CognifyConfig::default();
    let r = improve(params(
        &h,
        &config,
        "ds_empty_session",
        Some(vec!["empty_session".to_string()]),
        mock_llm(),
    ))
    .await
    .unwrap();

    use StageStatus::*;
    assert_eq!(
        statuses(&r),
        vec![
            ("feedback_weights", Completed, None),
            // Python's pre-check: no Q&A to persist, so no memify run.
            (
                "persist_session_qa",
                AlreadyCompleted,
                Some(REASON_NO_NEW_SESSION_ENTRIES)
            ),
            (
                "persist_agent_traces",
                AlreadyCompleted,
                Some(REASON_NO_NEW_TRACE_STEPS)
            ),
            (
                "extract_agent_context",
                Skipped,
                Some(REASON_AUTO_FEEDBACK_DISABLED)
            ),
            ("distill_sessions", Completed, None),
            (
                "update_user_preferences",
                Skipped,
                Some(REASON_PERSONALIZATION_DISABLED)
            ),
            (
                "build_truth_subspace",
                Skipped,
                Some(REASON_OPT_IN_DISABLED)
            ),
            ("review_conflicts", Skipped, Some(REASON_TURNED_OFF)),
            ("global_context_index", Skipped, Some(REASON_TURNED_OFF)),
        ]
    );
    assert_eq!(r.status(), ImproveStatus::Completed);
    assert_eq!(r.session_ids, ["empty_session"]);

    let counts = |name: &str| stage(&r, name).counts.clone();
    assert_eq!(counts("feedback_weights").get("sessions"), Some(&1));
    assert_eq!(
        counts("feedback_weights").get("entries_processed"),
        Some(&0)
    );
    assert!(counts("persist_session_qa").is_empty());
    assert!(stage(&r, "persist_session_qa").run.is_none());
    assert_eq!(counts("distill_sessions").get("documents"), Some(&0));
    assert_eq!(counts("distill_sessions").get("sessions_failed"), Some(&0));
}

/// Empty session ids count as none (Python filters them out).
#[tokio::test]
async fn improve_drops_empty_session_ids() {
    let h = make_harness().await;
    let config = CognifyConfig::default();
    let r = improve(params(
        &h,
        &config,
        "ds_blank_ids",
        Some(vec![String::new()]),
        mock_llm(),
    ))
    .await
    .unwrap();
    assert!(r.session_ids.is_empty());
    assert_eq!(
        stage(&r, "feedback_weights").reason.as_deref(),
        Some(REASON_NO_SESSION_IDS)
    );
}

/// A backend that does not store feedback weights skips the stage with
/// `backend_unsupported` (Python `FeedbackWeightsStage.gate`).
#[tokio::test]
async fn improve_skips_feedback_weights_on_an_unsupported_backend() {
    let h = make_harness().await;
    h.graph_db.set_supports_feedback_weights(false);
    let config = CognifyConfig::default();
    let r = improve(params(
        &h,
        &config,
        "ds_fw_unsupported",
        Some(vec!["fw_unsupported_session".to_string()]),
        mock_llm(),
    ))
    .await
    .unwrap();
    let fw = stage(&r, "feedback_weights");
    assert_eq!(fw.status, StageStatus::Skipped);
    assert_eq!(fw.reason.as_deref(), Some(REASON_BACKEND_UNSUPPORTED));
    assert_eq!(fw.duration_ms, 0);
}

/// Without a usable LLM the stages that draft text with one are skipped with
/// `no_llm_configured`; the session bridging itself still runs.
#[tokio::test]
async fn improve_without_an_llm_skips_the_llm_stages() {
    let h = make_harness().await;
    let config = CognifyConfig::default();
    let llm: Arc<dyn cognee_llm::Llm> = Arc::new(cognee_llm::UnconfiguredLlm::new("openai"));
    let mut p = params(
        &h,
        &config,
        "ds_keyless",
        Some(vec!["keyless_session".to_string()]),
        llm,
    );
    p.auto_feedback = true;
    let r = improve(p).await.unwrap();
    for name in ["extract_agent_context", "distill_sessions"] {
        let s = stage(&r, name);
        assert_eq!(s.status, StageStatus::Skipped, "{name}");
        assert_eq!(
            s.reason.as_deref(),
            Some(REASON_NO_LLM_CONFIGURED),
            "{name}"
        );
    }
    // The session has no Q&A: the stage ran and found nothing new.
    assert_eq!(
        stage(&r, "persist_session_qa").status,
        StageStatus::AlreadyCompleted
    );
}

/// The fatal stage stops the run: missing session backends error
/// `feedback_weights` (non-fatal, recorded) and then `persist_session_qa`,
/// which aborts with the partial result and the rest skipped
/// `aborted_by_fatal_stage` (Python `test_fatal_stage_stops_run_and_raises_with_partial_result`).
#[tokio::test]
async fn improve_aborts_when_the_fatal_stage_errors() {
    let h = make_harness().await;
    let config = CognifyConfig::default();
    let mut p = params(
        &h,
        &config,
        "ds_nosess",
        Some(vec!["aborted_session".to_string()]),
        mock_llm(),
    );
    p.session_store = None;
    p.session_manager = None;
    p.add_pipeline = None;

    let error = improve(p).await.unwrap_err();
    let ApiError::ImproveAborted {
        result,
        budget_exhausted,
    } = &error
    else {
        panic!("expected ImproveAborted, got {error:?}");
    };
    assert!(!budget_exhausted);
    assert!(
        error
            .to_string()
            .starts_with("improve: fatal stage 'persist_session_qa' errored: "),
        "{error}"
    );
    let recorded = statuses(result);
    assert_eq!(recorded.len(), DEFAULT_STAGES.len());
    assert_eq!(recorded[0].1, StageStatus::Errored);
    assert_eq!(recorded[1].1, StageStatus::Errored);
    for (_, status, reason) in &recorded[2..] {
        assert_eq!(*status, StageStatus::Skipped);
        assert_eq!(*reason, Some(REASON_ABORTED_BY_FATAL_STAGE));
    }
    assert_eq!(result.error, result.stages[1].error);
    assert_eq!(result.status(), ImproveStatus::Errored);
}

/// Stage 7 (`build_truth_subspace`) is opt-in. With sessions present, the flag
/// set, and the dataset resolvable, the stage runs: an empty session distils
/// no learnings, so the build completes with nothing built.
#[tokio::test]
async fn improve_records_build_truth_subspace_when_opted_in() {
    let h = make_harness().await;
    let config = CognifyConfig::default();
    let mut p = params(
        &h,
        &config,
        "ds_truth",
        Some(vec!["truth_optin_session".to_string()]),
        mock_llm(),
    );
    create_dataset(&h, "ds_truth", p.owner_id).await;
    p.build_truth_subspace = true;
    let r = improve(p).await.unwrap();

    let stage = truth_stage(&r);
    assert_eq!(stage.status, StageStatus::Completed, "{stage:?}");
    assert_eq!(stage.reason, None);
    assert_eq!(stage.error, None);
    assert_eq!(stage.counts.get("anchors"), Some(&0));
    assert_eq!(stage.counts.get("nodes_skipped"), Some(&0));
}

/// The one truth-stage record an `improve()` run reports.
fn truth_stage(r: &ImproveResult) -> &StageResult {
    let mut stages = r.stages.iter().filter(|s| s.stage == TRUTH_SUBSPACE_STAGE);
    let stage = stages.next().expect("a build_truth_subspace stage record");
    assert!(stages.next().is_none(), "exactly one truth stage record");
    stage
}

/// With the flag set but a graph backend that cannot store truth state, the
/// stage is skipped with `backend_unsupported` by its gate, before the build
/// runs — Python's `BuildTruthSubspaceStage.gate`.
#[tokio::test]
async fn improve_skips_build_truth_subspace_on_an_unsupported_backend() {
    let h = make_harness().await;
    h.graph_db.set_supports_truth_state(false);
    let config = CognifyConfig::default();
    let mut p = params(
        &h,
        &config,
        "ds_truth_unsupported",
        Some(vec!["truth_unsupported_session".to_string()]),
        mock_llm(),
    );
    create_dataset(&h, "ds_truth_unsupported", p.owner_id).await;
    p.build_truth_subspace = true;
    let r = improve(p).await.unwrap();

    let stage = truth_stage(&r);
    assert_eq!(stage.status, StageStatus::Skipped);
    assert_eq!(stage.reason.as_deref(), Some(REASON_BACKEND_UNSUPPORTED));
    assert_eq!(stage.duration_ms, 0, "a gated stage never ran");
}

/// One document of `dataset_id` with one chunk naming `entity`, so the
/// global context index has a bucket and a root to write.
async fn seed_document(h: &Harness, dataset_id: Uuid, owner: Uuid, entity: &str) -> Uuid {
    use cognee_database::ops::{data as data_ops, datasets as ds_ops};
    use cognee_graph::GraphDBTraitExt;
    let data_id = Uuid::new_v4();
    let data = cognee::models::Data::builder(
        data_id,
        "notes.md",
        "file:///tmp/notes.md",
        "notes.md",
        "md",
        "text/markdown",
        data_id.simple().to_string(),
        owner,
    )
    .build();
    data_ops::create_data(&h.db, data).await.unwrap();
    ds_ops::attach_data_to_dataset(&h.db, dataset_id, data_id)
        .await
        .unwrap();
    let chunk = format!("chunk-{entity}");
    h.graph_db
        .add_node(&serde_json::json!({"id": chunk, "type": "DocumentChunk", "document_id": data_id.to_string()}))
        .await
        .unwrap();
    h.graph_db
        .add_node(&serde_json::json!({"id": entity, "type": "Entity", "name": entity}))
        .await
        .unwrap();
    h.graph_db
        .add_edge(&chunk, entity, "contains", None)
        .await
        .unwrap();
    data_id
}

async fn index_node_texts(h: &Harness) -> Vec<String> {
    let (nodes, _) = h.graph_db.get_graph_data().await.unwrap();
    let mut texts: Vec<String> = nodes
        .into_iter()
        .filter(|(_, p)| p.get("type") == Some(&serde_json::json!("GlobalContextSummary")))
        .filter_map(|(_, p)| p.get("text").and_then(Value::as_str).map(str::to_string))
        .collect();
    texts.sort();
    texts
}

/// Stage 9 (`global_context_index`) is on by default (`improve.global_context_index`;
/// this test forces it on with `Some(true)`) and needs no sessions. It
/// builds Python's default `from_entities` index: one bucket per document
/// and a root, with no LLM call (Python `test_improve_global_context_index`).
#[tokio::test]
async fn improve_builds_the_global_context_index() {
    let h = make_harness().await;
    let config = CognifyConfig::default();
    let mut p = params(&h, &config, "ds_gcidx", None, mock_llm());
    let owner = p.owner_id;
    let dataset_id = create_dataset(&h, "ds_gcidx", owner).await;
    seed_document(&h, dataset_id, owner, "Alice").await;
    p.build_global_context_index = Some(true);
    let r = improve(p).await.unwrap();

    let gci = stage(&r, "global_context_index");
    assert_eq!(gci.status, StageStatus::Completed);
    assert_eq!(gci.counts.get("nodes_written"), Some(&2));
    assert_eq!(r.status(), ImproveStatus::Completed);
    // Python's completed memify run (`StageResult.from_pipeline_run`).
    let run = gci.run.as_ref().expect("a completed build reports its run");
    assert_eq!(run.dataset_id, dataset_id);
    assert_eq!(run.dataset_name, "ds_gcidx");
    let wire = serde_json::to_value(&r).unwrap();
    let wire_run = &wire["stages"][8]["run"];
    assert_eq!(wire_run["status"], "PipelineRunCompleted");
    assert_eq!(wire_run["dataset_id"], dataset_id.to_string());
    assert_eq!(wire_run["data_ids"], serde_json::json!([]));
    assert_eq!(
        wire_run["data_ingestion_info"][0]["run_info"]["pipeline_run_id"],
        run.pipeline_run_id.to_string()
    );
    // The stages that did not run carry none.
    assert!(r.stages[..8].iter().all(|s| s.run.is_none()));
    assert_eq!(
        index_node_texts(&h).await,
        [
            "Topics: Entity (1)\nEntities: Alice\nDocuments: notes.md",
            "notes.md\nEntity: Alice",
        ]
    );
}

/// A background run (dispatched by its host) runs the same stages, the
/// global context index included, and says it was a background run.
#[tokio::test]
async fn improve_runs_global_context_index_in_background() {
    let h = make_harness().await;
    let config = CognifyConfig::default();
    h.graph_db
        .add_edge("node_a", "node_b", "related_to", None)
        .await
        .unwrap();
    let mut p = params(&h, &config, "ds_gcidx_bg", None, mock_llm());
    p.build_global_context_index = Some(true);
    p.run_in_background = true;
    let r = improve(p).await.unwrap();

    assert!(r.background && r.finished);
    assert_eq!(
        stage(&r, "global_context_index").status,
        StageStatus::Completed
    );
}

/// `distill_sessions` publishes a lesson through the full curate → accept →
/// publish → cognify path, and reports it in its counts.
#[tokio::test]
async fn improve_reports_distilled_lessons() {
    let h = make_harness().await;
    let config = CognifyConfig::default();
    let session_id = "distill_optin_session";
    let p = params(
        &h,
        &config,
        "ds_distill",
        Some(vec![session_id.to_string()]),
        schema_llm(false),
    );
    seed_qa(&h, p.owner_id, session_id).await;
    let r = improve(p).await.unwrap();

    let persist = stage(&r, "persist_session_qa");
    assert_eq!(persist.status, StageStatus::Completed, "{persist:?}");
    assert_eq!(persist.counts.get("sessions_persisted"), Some(&1));
    let distill = stage(&r, "distill_sessions");
    assert_eq!(distill.status, StageStatus::Completed, "{distill:?}");
    assert!(distill.counts["documents"] > 0, "{distill:?}");
    assert_eq!(distill.counts.get("sessions_completed"), Some(&1));
    assert!(
        r.dataset_id.is_some(),
        "persist_session_qa created the dataset"
    );
    // `feedback_weights` completed before the dataset existed: no dataset
    // id to report, so no run. `persist_session_qa` created it and reports
    // its run over it.
    let feedback = stage(&r, "feedback_weights");
    assert_eq!(feedback.status, StageStatus::Completed, "{feedback:?}");
    assert!(feedback.run.is_none(), "{feedback:?}");
    assert_eq!(persist.run.as_ref().map(|run| run.dataset_id), r.dataset_id);
}

/// `session_summary_v1`: `distill_sessions` publishes one summary document
/// per session (`summaries`), skips an unchanged session, and replaces the
/// document in place through `update()` once the session grows; recall's
/// `latest_session_summary` reads the published summary.
#[tokio::test]
async fn improve_publishes_and_refreshes_the_session_summary() {
    let h = make_harness().await;
    let config = CognifyConfig::default();
    let session_id = "summary_session";
    let p = params(
        &h,
        &config,
        "ds_summary",
        Some(vec![session_id.to_string()]),
        schema_llm(false),
    );
    let owner = p.owner_id;
    let run_again = |owner: Uuid| {
        let mut p = params(
            &h,
            &config,
            "ds_summary",
            Some(vec![session_id.to_string()]),
            schema_llm(false),
        );
        p.owner_id = owner;
        p
    };
    seed_qa(&h, owner, session_id).await;
    let r = improve(p).await.unwrap();

    let distill = stage(&r, "distill_sessions");
    assert_eq!(distill.status, StageStatus::Completed, "{distill:?}");
    assert_eq!(distill.counts.get("summaries"), Some(&1), "{distill:?}");
    assert_eq!(distill.counts.get("summaries_failed"), Some(&0));
    let dataset_id = r.dataset_id.expect("the dataset exists");
    let user = owner.to_string();
    let summary = cognee_session::latest_session_summary(&h.session_manager, session_id, &user)
        .await
        .unwrap()
        .expect("the summary is published");
    assert_eq!(summary["outcome"], "TerraScout indexes nightly");
    let state = cognee_session::session_summary_watermark(&dataset_id.to_string())
        .read_value(&h.session_manager, Some(session_id), Some(&user))
        .await
        .unwrap()
        .unwrap();
    let data_id = state["data_id"].as_str().unwrap().to_string();
    let data = cognee_database::DeleteDb::get_dataset_data(&*h.db, dataset_id)
        .await
        .unwrap();
    let document = data
        .iter()
        .find(|d| d.id.to_string() == data_id)
        .expect("the summary document is in the dataset");
    let node_set = format!("{:?}", document.node_set);
    assert!(node_set.contains("session_summaries"), "{node_set}");

    // Unchanged session: no new summary.
    let r = improve(run_again(owner)).await.unwrap();
    assert_eq!(
        stage(&r, "distill_sessions").counts.get("summaries"),
        Some(&0)
    );

    // A new turn: the summary is republished into the same document.
    h.session_store
        .create_qa_entry(
            session_id,
            Some(&user),
            "Does TerraScout index on weekends?",
            "Yes, nightly includes weekends.",
            None,
        )
        .await
        .unwrap();
    let r = improve(run_again(owner)).await.unwrap();
    let distill = stage(&r, "distill_sessions");
    assert_eq!(distill.counts.get("summaries"), Some(&1), "{distill:?}");
    let state = cognee_session::session_summary_watermark(&dataset_id.to_string())
        .read_value(&h.session_manager, Some(session_id), Some(&user))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(state["data_id"].as_str(), Some(data_id.as_str()));
    let summaries = cognee_database::DeleteDb::get_dataset_data(&*h.db, dataset_id)
        .await
        .unwrap()
        .into_iter()
        .filter(|d| format!("{:?}", d.node_set).contains("session_summaries"))
        .count();
    assert_eq!(summaries, 1, "one summary document per session");
}

/// A stage that errors on an existing dataset reports no run, as Python's
/// failed memify run raises out of the stage (`stage.py:79-84`); the stage
/// before it, which completed on the same dataset, does.
#[tokio::test]
async fn an_errored_stage_on_an_existing_dataset_reports_no_run() {
    let h = make_harness().await;
    let config = CognifyConfig::default();
    let session_id = "errored_run_session";
    // Every summary fails, so the session Q&A's cognify fails.
    let llm: Arc<dyn cognee_llm::Llm> = Arc::new(FailingSummaryLlm {
        inner: SchemaDispatchLlm {
            accepted_statement: "TerraScout indexes data nightly.".to_string(),
            curator_out_of_budget: false,
            agent_lessons_fail: false,
        },
        ok_summaries: std::sync::atomic::AtomicUsize::new(0),
    });
    let mut p = params(
        &h,
        &config,
        "ds_errored_run",
        Some(vec![session_id.to_string()]),
        llm,
    );
    let dataset_id = create_dataset(&h, "ds_errored_run", p.owner_id).await;
    p.dataset_id = Some(dataset_id);
    seed_qa(&h, p.owner_id, session_id).await;

    let error = improve(p).await.unwrap_err();
    let ApiError::ImproveAborted { result, .. } = &error else {
        panic!("expected ImproveAborted, got {error:?}");
    };
    let feedback = stage(result, "feedback_weights");
    assert_eq!(feedback.status, StageStatus::Completed, "{feedback:?}");
    assert_eq!(
        feedback.run.as_ref().map(|run| run.dataset_id),
        Some(dataset_id)
    );
    let persist = stage(result, "persist_session_qa");
    assert_eq!(persist.status, StageStatus::Errored, "{persist:?}");
    assert!(persist.run.is_none(), "{persist:?}");
}

/// A caller that already resolved (and authorized) the dataset passes its id,
/// as Python's `improve(dataset=<UUID>)`: every session-fed stage (session
/// Q&A, agent trace feedback, distilled lessons) adds into
/// that dataset even though another user owns it, and nothing is created
/// under the caller (a by-name add would have made a same-named one).
#[tokio::test]
async fn improve_with_dataset_id_targets_a_dataset_the_caller_does_not_own() {
    let h = make_harness().await;
    let config = CognifyConfig::default();
    let session_id = "shared_ds_session";
    let shared = create_dataset(&h, "shared_ds", Uuid::new_v4()).await;
    let mut p = params(
        &h,
        &config,
        "shared_ds",
        Some(vec![session_id.to_string()]),
        schema_llm(false),
    );
    p.dataset_id = Some(shared);
    let caller = p.owner_id;
    seed_qa(&h, caller, session_id).await;
    // A trace step with feedback, so the trace stage adds into the dataset too.
    h.session_manager
        .add_agent_trace_step(
            &caller.to_string(),
            Some(session_id),
            "search",
            "success",
            "",
            "",
            serde_json::json!({}),
            None,
            "",
            false,
        )
        .await
        .unwrap();
    let r = improve(p).await.unwrap();

    assert_eq!(r.dataset_id, Some(shared));
    // The memify-backed session stages report their run over the dataset;
    // distillation runs no memify pipeline in Python, so it carries none.
    let mut run_ids = Vec::new();
    for name in [
        "feedback_weights",
        "persist_session_qa",
        "persist_agent_traces",
    ] {
        let s = stage(&r, name);
        assert_eq!(s.status, StageStatus::Completed, "{s:?}");
        let run = s
            .run
            .as_ref()
            .unwrap_or_else(|| panic!("{name} has no run"));
        assert_eq!(
            (run.dataset_id, run.dataset_name.as_str()),
            (shared, "shared_ds")
        );
        run_ids.push(run.pipeline_run_id);
    }
    run_ids.sort();
    run_ids.dedup();
    assert_eq!(run_ids.len(), 3, "each stage run has its own run id");
    assert!(stage(&r, "distill_sessions").run.is_none());
    let persist = stage(&r, "persist_session_qa");
    assert_eq!(persist.status, StageStatus::Completed, "{persist:?}");
    assert_eq!(persist.counts.get("sessions_persisted"), Some(&1));
    let traces = stage(&r, "persist_agent_traces");
    assert_eq!(traces.status, StageStatus::Completed, "{traces:?}");
    assert_eq!(traces.counts.get("windows"), Some(&1));
    let distill = stage(&r, "distill_sessions");
    assert_eq!(distill.status, StageStatus::Completed, "{distill:?}");
    assert!(distill.counts["documents"] > 0, "{distill:?}");

    let in_shared = cognee_database::DeleteDb::get_dataset_data(&*h.db, shared)
        .await
        .unwrap();
    assert!(
        !in_shared.is_empty(),
        "the session text and lessons land in the shared dataset"
    );
    let callers_own = cognee_database::DeleteDb::list_datasets_by_owner(&*h.db, caller)
        .await
        .unwrap();
    assert!(
        callers_own.is_empty(),
        "no dataset is created under the caller: {callers_own:?}"
    );
}

/// A [`SchemaDispatchLlm`] whose cognify summarization fails after
/// `ok_summaries` calls: the session persist (one summary) succeeds, then the
/// distill stage's publish-and-cognify fails.
struct FailingSummaryLlm {
    inner: SchemaDispatchLlm,
    ok_summaries: std::sync::atomic::AtomicUsize,
}

#[async_trait]
impl cognee_llm::Llm for FailingSummaryLlm {
    async fn generate(
        &self,
        messages: Vec<Message>,
        options: Option<GenerationOptions>,
    ) -> Result<GenerationResponse, LlmError> {
        self.inner.generate(messages, options).await
    }

    async fn create_structured_output_with_messages_raw(
        &self,
        messages: Vec<Message>,
        json_schema: &Value,
        options: Option<GenerationOptions>,
    ) -> Result<Value, LlmError> {
        let schema = json_schema.to_string();
        let is_summary = !schema.contains("why_learned")
            && !schema.contains("working_statement")
            && !schema.contains("environment_facts")
            && schema.contains("summary");
        if is_summary {
            use std::sync::atomic::Ordering;
            let left = self.ok_summaries.load(Ordering::SeqCst);
            if left == 0 {
                return Err(LlmError::ApiError("summary budget exhausted".to_string()));
            }
            self.ok_summaries.store(left - 1, Ordering::SeqCst);
        }
        self.inner
            .create_structured_output_with_messages_raw(messages, json_schema, options)
            .await
    }

    fn model(&self) -> std::borrow::Cow<'_, str> {
        std::borrow::Cow::from("failing-summary")
    }
}

/// Python reports `distill_sessions` errored when a session's distillation
/// fails, keeping the last error and the failure count (`DistillSessionsStage.run`,
/// `cognee/modules/improve/stages.py`), and the run's status follows.
#[tokio::test]
async fn improve_reports_a_distill_failure_as_an_errored_stage() {
    let h = make_harness().await;
    let config = CognifyConfig::default();
    let session_id = "distill_fail_session";
    let llm: Arc<dyn cognee_llm::Llm> = Arc::new(FailingSummaryLlm {
        inner: SchemaDispatchLlm {
            accepted_statement: "TerraScout indexes data nightly.".to_string(),
            curator_out_of_budget: false,
            agent_lessons_fail: false,
        },
        ok_summaries: std::sync::atomic::AtomicUsize::new(1),
    });
    let p = params(
        &h,
        &config,
        "ds_distill_fail",
        Some(vec![session_id.to_string()]),
        llm,
    );
    seed_qa(&h, p.owner_id, session_id).await;
    let r = improve(p).await.unwrap();

    let persist = stage(&r, "persist_session_qa");
    assert_eq!(persist.status, StageStatus::Completed, "{persist:?}");
    let distill = stage(&r, "distill_sessions");
    assert_eq!(distill.status, StageStatus::Errored, "{distill:?}");
    assert!(
        distill.error.is_some(),
        "the last error is kept: {distill:?}"
    );
    assert_eq!(distill.counts.get("sessions_failed"), Some(&1));
    assert_eq!(r.status(), ImproveStatus::Errored);
}

/// An explicit dataset id that names no dataset is an error, not a silent run
/// against a dataset created by name (Python `load_or_create_datasets` raises
/// for a UUID matching no dataset).
#[tokio::test]
async fn improve_with_an_unknown_dataset_id_is_an_error() {
    let h = make_harness().await;
    let config = CognifyConfig::default();
    let mut p = params(&h, &config, "ds_unknown_id", None, mock_llm());
    p.dataset_id = Some(Uuid::new_v4());
    let err = improve(p)
        .await
        .expect_err("an unknown dataset id must fail");
    assert!(err.to_string().contains("not found"), "{err}");
}

/// An exhausted LLM budget in a non-fatal stage ends the run there: the
/// stage is errored and every later stage is skipped `budget_exhausted`,
/// without an error (Python `test_improve_budget_exhaustion.py`).
#[tokio::test]
async fn improve_stops_on_an_exhausted_llm_budget() {
    let h = make_harness().await;
    let config = CognifyConfig::default();
    let session_id = "budget_session";
    let p = params(
        &h,
        &config,
        "ds_budget",
        Some(vec![session_id.to_string()]),
        schema_llm(true),
    );
    seed_qa(&h, p.owner_id, session_id).await;
    let r = improve(p).await.unwrap();

    let distill = stage(&r, "distill_sessions");
    assert_eq!(distill.status, StageStatus::Errored, "{distill:?}");
    assert_eq!(distill.counts.get("sessions_failed"), Some(&1));
    let after: Vec<_> = statuses(&r).into_iter().skip(5).collect();
    assert_eq!(after.len(), 4);
    for (name, status, reason) in after {
        assert_eq!(status, StageStatus::Skipped, "{name}");
        assert_eq!(reason, Some(REASON_BUDGET_EXHAUSTED), "{name}");
    }
    assert_eq!(r.error, None);
    assert_eq!(r.status(), ImproveStatus::Errored);
}

/// Under per-dataset storage (`ENABLE_BACKEND_ACCESS_CONTROL`) the graph
/// stages read the dataset's own graph: with routing engines that fail
/// outside a dataset scope, the global context index still runs.
#[tokio::test]
async fn improve_runs_the_graph_stages_in_the_dataset_under_per_dataset_storage() {
    let h = make_harness().await;
    let stores = cognee_test_utils::PerDatasetMocks::new();
    let config = CognifyConfig::default();
    let mut p = params(&h, &config, "ds_per_dataset", None, mock_llm());
    let dataset_id = create_dataset(&h, "ds_per_dataset", p.owner_id).await;
    p.graph_db = stores.graph_db();
    p.vector_db = stores.vector_db();
    p.build_global_context_index = Some(true);
    let r = improve(p).await.unwrap();

    assert_eq!(
        stage(&r, "global_context_index").status,
        StageStatus::Completed
    );
    assert_eq!(r.dataset_id, Some(dataset_id));
    assert_eq!(
        stores.graph_datasets(),
        vec![dataset_id],
        "the stages read the dataset's graph"
    );
}

/// `improve.stages_disabled` skips the named stages with
/// `disabled_by_config`, ahead of every other gate (Python
/// `test_improve_orchestration` / `test_stage_gates`
/// `test_disabled_by_config_wins_over_everything`).
#[tokio::test]
async fn stages_disabled_by_config_are_skipped_first() {
    let h = make_harness().await;
    let config = CognifyConfig::default();
    let mut p = params(
        &h,
        &config,
        "ds_disabled",
        Some(vec!["disabled_session".to_string()]),
        mock_llm(),
    );
    p.config = ImproveConfig {
        stages_disabled: vec![
            "feedback_weights".to_string(),
            "distill_sessions".to_string(),
            // A graph-only stage the caller opted into: the config still wins.
            "global_context_index".to_string(),
        ],
        ..ImproveConfig::default()
    };
    p.build_global_context_index = Some(true);
    let r = improve(p).await.unwrap();
    for name in [
        "feedback_weights",
        "distill_sessions",
        "global_context_index",
    ] {
        let s = stage(&r, name);
        assert_eq!(s.status, StageStatus::Skipped, "{name}");
        assert_eq!(
            s.reason.as_deref(),
            Some(REASON_DISABLED_BY_CONFIG),
            "{name}"
        );
        assert_eq!(s.duration_ms, 0, "{name}");
    }
    // The session has no Q&A: the stage ran and found nothing new.
    assert_eq!(
        stage(&r, "persist_session_qa").status,
        StageStatus::AlreadyCompleted
    );
    assert_eq!(r.stages.len(), DEFAULT_STAGES.len());
}

/// An invalid configuration fails the run before any stage, loudly: a
/// disabled fatal stage, an unknown stage name, an out-of-range alpha.
#[tokio::test]
async fn improve_rejects_an_invalid_configuration_before_any_stage() {
    let h = make_harness().await;
    let config = CognifyConfig::default();
    let bad_configs = [
        ImproveConfig {
            stages_disabled: vec!["persist_session_qa".to_string()],
            ..ImproveConfig::default()
        },
        ImproveConfig {
            stages_disabled: vec!["persist_sesion_qa".to_string()],
            ..ImproveConfig::default()
        },
        ImproveConfig {
            feedback_alpha: 0.0,
            ..ImproveConfig::default()
        },
    ];
    for bad in bad_configs {
        let mut p = params(&h, &config, "ds_bad_config", None, mock_llm());
        p.config = bad.clone();
        let err = improve(p).await.unwrap_err();
        assert!(
            matches!(err, ApiError::InvalidArgument(_)),
            "{bad:?}: {err}"
        );
    }
    let mut p = params(&h, &config, "ds_bad_alpha", None, mock_llm());
    p.feedback_alpha = Some(1.5);
    let err = improve(p).await.unwrap_err();
    assert!(err.to_string().contains("feedback_alpha"), "{err}");
}

/// Python's `test_improve_agent_context.py`: with automatic session context
/// on, each session's pending trace steps become agent lessons, counted as
/// `lessons`; the watermark makes a re-run find nothing pending. Without it
/// the stage is skipped with `auto_feedback_disabled`.
#[tokio::test]
async fn extract_agent_context_turns_pending_traces_into_lessons() {
    let h = make_harness().await;
    let config = CognifyConfig::default();
    let owner = Uuid::new_v4();
    let user = owner.to_string();
    for session in ["agent_a", "agent_b"] {
        for step in ["index", "search"] {
            h.session_manager
                .add_agent_trace_step(
                    &user,
                    Some(session),
                    step,
                    "success",
                    "",
                    "",
                    serde_json::json!({}),
                    None,
                    "",
                    false,
                )
                .await
                .unwrap();
        }
    }
    let run = |auto_feedback: bool| {
        let mut p = params(
            &h,
            &config,
            "ds_agent_context",
            Some(vec!["agent_a".to_string(), "agent_b".to_string()]),
            schema_llm(false),
        );
        p.owner_id = owner;
        p.auto_feedback = auto_feedback;
        p
    };

    let off = improve(run(false)).await.unwrap();
    let s = stage(&off, "extract_agent_context");
    assert_eq!(
        (s.status, s.reason.as_deref()),
        (StageStatus::Skipped, Some(REASON_AUTO_FEEDBACK_DISABLED))
    );

    let r = improve(run(true)).await.unwrap();
    let s = stage(&r, "extract_agent_context");
    assert_eq!(s.status, StageStatus::Completed, "{s:?}");
    assert_eq!(s.counts.get("lessons"), Some(&2));
    assert_eq!(s.counts.get("sessions_failed"), Some(&0));
    let rows = h
        .session_manager
        .get_session_context_entries(Some("agent_a"), Some(&user))
        .await
        .unwrap();
    let lessons = cognee_session::coerce_active_context_entries(&rows).unwrap();
    assert_eq!(lessons.len(), 1);
    assert_eq!(
        (
            lessons[0].context_profile.as_str(),
            lessons[0].section.as_str()
        ),
        ("agent", "tool_rules")
    );

    // Nothing is pending any more.
    let again = improve(run(true)).await.unwrap();
    let s = stage(&again, "extract_agent_context");
    assert_eq!(s.status, StageStatus::Completed);
    assert_eq!(s.counts.get("lessons"), Some(&0));
}

/// Python's `test_one_failing_session_does_not_block_others`: an extraction
/// failure is counted, and errors the stage without aborting the run.
#[tokio::test]
async fn a_failed_agent_context_extraction_errors_only_its_stage() {
    let h = make_harness().await;
    let config = CognifyConfig::default();
    let owner = Uuid::new_v4();
    h.session_manager
        .add_agent_trace_step(
            &owner.to_string(),
            Some("agent_fail"),
            "index",
            "error",
            "",
            "",
            serde_json::json!({}),
            None,
            "exit 1",
            false,
        )
        .await
        .unwrap();
    let llm = Arc::new(SchemaDispatchLlm {
        accepted_statement: "TerraScout indexes data nightly.".to_string(),
        curator_out_of_budget: false,
        agent_lessons_fail: true,
    });
    let mut p = params(
        &h,
        &config,
        "ds_agent_fail",
        Some(vec!["agent_fail".to_string()]),
        llm,
    );
    p.owner_id = owner;
    p.auto_feedback = true;
    let r = improve(p).await.unwrap();
    let s = stage(&r, "extract_agent_context");
    assert_eq!(s.status, StageStatus::Errored);
    assert!(
        s.error.as_deref().unwrap().contains("extraction down"),
        "{s:?}"
    );
    assert_eq!(s.counts.get("lessons"), Some(&0));
    assert_eq!(s.counts.get("sessions_failed"), Some(&1));
    // A non-fatal stage: the later stages still ran.
    assert_eq!(stage(&r, "distill_sessions").status, StageStatus::Completed);
    assert_eq!(r.status(), ImproveStatus::Errored);
}

/// `update_user_preferences` end to end: a turn rated 5 that used two graph
/// nodes writes two `prefers` edges from the user's preference node; a re-run
/// with nothing new is `completed` with the reason `no_changes`. Off, the
/// stage is skipped with `personalization_disabled`.
#[tokio::test]
async fn update_user_preferences_writes_prefers_edges() {
    use cognee::search::user_preferences::{load_preference_state, node_turn_counter};

    let h = make_harness().await;
    let config = CognifyConfig::default();
    let owner = Uuid::new_v4();
    let user = owner.to_string();
    for id in ["pref-node-1", "pref-node-2"] {
        h.graph_db
            .add_node_raw(serde_json::json!({"id": id, "type": "Entity", "name": id}))
            .await
            .unwrap();
    }
    let qa_id = h
        .session_manager
        .save_qa(
            Some("personal_session"),
            Some(&user),
            "How does TerraScout index data?",
            "TerraScout indexes nightly.",
            None,
            Some(cognee_session::UsedGraphElementIds {
                node_ids: vec!["pref-node-1".to_string(), "pref-node-2".to_string()],
                edge_ids: vec![],
            }),
            None,
        )
        .await
        .unwrap();
    h.session_manager
        .add_feedback(Some("personal_session"), Some(&user), &qa_id, None, Some(5))
        .await
        .unwrap();
    let run = |enabled: bool| {
        let mut p = params(
            &h,
            &config,
            "ds_personal",
            Some(vec!["personal_session".to_string()]),
            schema_llm(false),
        );
        p.owner_id = owner;
        p.personalization = cognee::search::PreferenceConfig {
            enabled,
            ..Default::default()
        };
        p
    };

    let off = improve(run(false)).await.unwrap();
    assert_eq!(
        stage(&off, "update_user_preferences").reason.as_deref(),
        Some(REASON_PERSONALIZATION_DISABLED)
    );

    let r = improve(run(true)).await.unwrap();
    let s = stage(&r, "update_user_preferences");
    assert_eq!(
        (s.status, s.reason.as_deref()),
        (StageStatus::Completed, None)
    );
    assert_eq!(s.counts.get("turns_applied"), Some(&1));
    assert_eq!(s.counts.get("edges_written"), Some(&2));
    let dataset = r.dataset_id.expect("the session stage created the dataset");
    let (node, weights) = load_preference_state(h.graph_db.as_ref(), &user, &dataset.to_string())
        .await
        .unwrap()
        .expect("the preference node");
    assert_eq!(node_turn_counter(&node), 1);
    // 0.5 + 0.3 * (1.0 - 0.5)
    assert_eq!(weights["pref-node-1"].weight, 0.65);
    assert_eq!(weights["pref-node-2"].weight, 0.65);

    let again = improve(run(true)).await.unwrap();
    let s = stage(&again, "update_user_preferences");
    assert_eq!(
        (s.status, s.reason.as_deref()),
        (StageStatus::Completed, Some(REASON_NO_CHANGES))
    );
    assert_eq!(s.counts.get("edges_written"), Some(&0));
}

/// `improve.review_conflicts` / `review_conflicts=` decide whether the stage
/// runs: on by default, then its own gates (no LLM), then `not_ported`; off
/// reports `turned_off`. An explicit value beats the setting both ways.
#[tokio::test]
async fn review_conflicts_follows_setting_and_per_call_override() {
    let h = make_harness().await;
    let config = CognifyConfig::default();
    let reason = |r: &cognee::api::ImproveResult| {
        stage(r, "review_conflicts")
            .reason
            .clone()
            .unwrap_or_default()
    };
    let setting = |on: bool| ImproveConfig {
        review_conflicts: on,
        ..ImproveConfig::default()
    };
    let run = |name: &'static str, on: bool, arg: Option<bool>, llm| {
        let mut p = params(&h, &config, name, None, llm);
        p.config = setting(on);
        p.review_conflicts = arg;
        async move { improve(p).await.unwrap() }
    };

    // The shipped default is on.
    assert!(ImproveConfig::default().review_conflicts);
    assert_eq!(
        reason(&run("ds_rc_on", true, None, mock_llm()).await),
        REASON_NOT_PORTED
    );
    assert_eq!(
        reason(&run("ds_rc_off", false, None, mock_llm()).await),
        REASON_TURNED_OFF
    );
    // Explicit off beats an on setting; explicit on beats an off setting.
    assert_eq!(
        reason(&run("ds_rc_arg_off", true, Some(false), mock_llm()).await),
        REASON_TURNED_OFF
    );
    assert_eq!(
        reason(&run("ds_rc_arg_on", false, Some(true), mock_llm()).await),
        REASON_NOT_PORTED
    );
    // Edge evidence off: reported once the LLM gate passes; turned_off and
    // no_llm_configured still win over it.
    let no_evidence = CognifyConfig {
        edge_evidence_enabled: false,
        ..CognifyConfig::default()
    };
    let run_ne = |name: &'static str, on: bool, llm| {
        let mut p = params(&h, &no_evidence, name, None, llm);
        p.config = setting(on);
        p.review_conflicts = None;
        async move { improve(p).await.unwrap() }
    };
    assert_eq!(
        reason(&run_ne("ds_rc_ne", true, mock_llm()).await),
        REASON_EDGE_EVIDENCE_DISABLED
    );
    assert_eq!(
        reason(&run_ne("ds_rc_ne_off", false, mock_llm()).await),
        REASON_TURNED_OFF
    );
    assert_eq!(
        reason(
            &run_ne(
                "ds_rc_ne_keyless",
                true,
                Arc::new(cognee_llm::UnconfiguredLlm::new("openai"))
            )
            .await
        ),
        REASON_NO_LLM_CONFIGURED
    );
    // Turned off wins over the LLM gate; otherwise a keyless install reports it.
    let keyless =
        || -> Arc<dyn cognee_llm::Llm> { Arc::new(cognee_llm::UnconfiguredLlm::new("openai")) };
    assert_eq!(
        reason(&run("ds_rc_keyless", true, None, keyless()).await),
        REASON_NO_LLM_CONFIGURED
    );
    assert_eq!(
        reason(&run("ds_rc_keyless_off", false, None, keyless()).await),
        REASON_TURNED_OFF
    );
}

/// `improve.global_context_index` decides when `build_global_context_index`
/// is `None`; an explicit value wins in either direction. Off is `turned_off`.
#[tokio::test]
async fn global_context_index_follows_setting_and_per_call_override() {
    let h = make_harness().await;
    let config = CognifyConfig::default();
    let status_of = |r: &cognee::api::ImproveResult| {
        let s = stage(r, "global_context_index");
        (s.status, s.reason.clone())
    };
    let run = |name: &'static str, on: bool, arg: Option<bool>| {
        let mut p = params(&h, &config, name, None, mock_llm());
        p.config = ImproveConfig {
            global_context_index: on,
            ..ImproveConfig::default()
        };
        p.build_global_context_index = arg;
        async move { improve(p).await.unwrap() }
    };

    assert!(ImproveConfig::default().global_context_index);
    let turned_off = (StageStatus::Skipped, Some(REASON_TURNED_OFF.to_string()));
    assert_eq!(status_of(&run("ds_gc_off", false, None).await), turned_off);
    assert_eq!(
        status_of(&run("ds_gc_arg_off", true, Some(false)).await),
        turned_off
    );
    // On (by setting, or by argument over an off setting): the stage ran.
    for (name, on, arg) in [
        ("ds_gc_on", true, None),
        ("ds_gc_arg_on", false, Some(true)),
    ] {
        let r = run(name, on, arg).await;
        assert_ne!(status_of(&r), turned_off, "{name}");
        assert_ne!(
            stage(&r, "global_context_index").status,
            StageStatus::Skipped,
            "{name}"
        );
    }
}

// ---------------------------------------------------------------------------
// The stage watermark (`already_completed: no_writes_since_last_improve`).
// ---------------------------------------------------------------------------

async fn log_write(h: &Harness, dataset_id: Uuid) {
    use cognee_database::{PipelineRunStatus, RelationalDb};
    Arc::clone(&h.db)
        .pipeline_runs()
        .log_pipeline_run(
            Uuid::new_v4(),
            Uuid::new_v4(),
            "cognify_pipeline",
            Some(dataset_id),
            PipelineRunStatus::Completed,
            None,
        )
        .await
        .unwrap();
}

/// A completed `global_context_index` stamps its start; the next run with no
/// write since reports `already_completed`; a write makes it run again
/// (Python `GlobalContextIndexStage`, `graph_changes.py`).
/// The stamp the `global_context_index` stage left on the dataset's improve
/// operation row (`run_info["global_context_index"]`).
async fn stamp_of(h: &Harness, dataset_id: Uuid) -> Option<StampedRun> {
    Arc::clone(&h.db)
        .pipeline_runs()
        .latest_stamped_run(
            dataset_id,
            IMPROVE_WRITE_PIPELINE_NAME,
            stage_watermark_key(StageKind::GlobalContextIndex),
        )
        .await
        .unwrap()
}

#[tokio::test]
async fn global_context_index_is_already_completed_without_writes_since_last_improve() {
    let h = make_harness().await;
    let config = CognifyConfig::default();
    let owner = Uuid::new_v4();
    let dataset_id = create_dataset(&h, "ds_watermark", owner).await;
    let run = || {
        let mut p = params(&h, &config, "ds_watermark", None, mock_llm());
        p.owner_id = owner;
        p.build_global_context_index = Some(true);
        improve(p)
    };

    let first = run().await.unwrap();
    assert_eq!(
        stage(&first, "global_context_index").status,
        StageStatus::Completed
    );
    let stamped = stamp_of(&h, dataset_id).await;
    let stamped = stamped.expect("a completed run stamps the stage");
    // Python's stamp, on the improve operation row: `{status, started_at}`.
    assert_eq!(stamped.stamp["status"], "completed");
    assert!(stamped.stamp["started_at"].is_string());

    let second = run().await.unwrap();
    assert!(stage(&first, "global_context_index").run.is_some());
    let gci = stage(&second, "global_context_index");
    assert_eq!(gci.status, StageStatus::AlreadyCompleted);
    // Python's `_already_completed`: no pipeline ran, so no run.
    assert!(gci.run.is_none());
    assert_eq!(
        gci.reason.as_deref(),
        Some(REASON_NO_WRITES_SINCE_LAST_IMPROVE)
    );
    assert_eq!(second.status(), ImproveStatus::Completed);

    log_write(&h, dataset_id).await;
    let third = run().await.unwrap();
    assert_eq!(
        stage(&third, "global_context_index").status,
        StageStatus::Completed
    );
}

/// A delete runs no pipeline, but it changes the dataset: like Python's
/// `forget` operation row, it records a `forget` row the change check counts,
/// so the next run rebuilds the index (Python `test_watermarks.py`
/// "deletion").
#[tokio::test]
async fn a_data_item_delete_invalidates_the_global_context_index() {
    let h = make_harness().await;
    let config = CognifyConfig::default();
    let owner = Uuid::new_v4();
    let rows = h
        .add_pipeline
        .add(
            vec![cognee::models::DataInput::Text("Alice likes tea.".into())],
            "ds_forget",
            owner,
            None,
        )
        .await
        .unwrap();
    let dataset_id = IngestDb::get_dataset_by_name_in_tenant(&*h.db, "ds_forget", owner, None)
        .await
        .unwrap()
        .unwrap()
        .id;
    let run = || {
        let mut p = params(&h, &config, "ds_forget", None, mock_llm());
        p.owner_id = owner;
        p.build_global_context_index = Some(true);
        improve(p)
    };
    let first = run().await.unwrap();
    assert_eq!(
        stage(&first, "global_context_index").status,
        StageStatus::Completed
    );
    assert_eq!(
        stage(&run().await.unwrap(), "global_context_index").status,
        StageStatus::AlreadyCompleted
    );

    {
        use cognee_database::RelationalDb;
        let delete = cognee_delete::DeleteService::new(
            Arc::clone(&h.storage),
            h.db.clone() as Arc<dyn cognee_database::DeleteDb>,
        )
        .with_pipeline_run_repo(Arc::clone(&h.db).pipeline_runs());
        delete
            .execute(&cognee_delete::DeleteRequest {
                scope: cognee_delete::DeleteScope::DataInDataset {
                    dataset_id,
                    data_id: rows[0].id,
                    delete_dataset_if_empty: false,
                },
                mode: cognee_delete::DeleteMode::Hard,
                memory_only: false,
            })
            .await
            .unwrap();
    }
    assert_eq!(
        stage(&run().await.unwrap(), "global_context_index").status,
        StageStatus::Completed,
        "the delete is a change"
    );
}

/// Python counts every non-noop improve as a change. Another run's `improve`
/// operation row makes the next run rebuild; a host's
/// own `improve_pipeline` row (the HTTP server's) does not count, so repeated
/// index-only runs stay `already_completed`.
#[tokio::test]
async fn an_improve_that_wrote_invalidates_the_index_and_a_host_row_does_not() {
    use cognee_database::{PipelineRunStatus, RelationalDb};
    let h = make_harness().await;
    let config = CognifyConfig::default();
    let owner = Uuid::new_v4();
    let dataset_id = create_dataset(&h, "ds_improve_write", owner).await;
    let run = |sessions: Option<Vec<String>>| {
        let mut p = params(&h, &config, "ds_improve_write", sessions, mock_llm());
        p.owner_id = owner;
        p.build_global_context_index = Some(true);
        improve(p)
    };
    run(None).await.unwrap();

    Arc::clone(&h.db)
        .pipeline_runs()
        .log_pipeline_run(
            Uuid::new_v4(),
            Uuid::new_v4(),
            IMPROVE_PIPELINE_NAME,
            Some(dataset_id),
            PipelineRunStatus::Completed,
            None,
        )
        .await
        .unwrap();
    assert_eq!(
        stage(&run(None).await.unwrap(), "global_context_index").status,
        StageStatus::AlreadyCompleted,
        "a host's improve row is not a change"
    );

    // The row a run records after its first writing stage (which stages
    // count is pinned by the orchestrator's unit tests).
    Arc::clone(&h.db)
        .pipeline_runs()
        .log_pipeline_run(
            Uuid::new_v4(),
            Uuid::new_v4(),
            IMPROVE_WRITE_PIPELINE_NAME,
            Some(dataset_id),
            PipelineRunStatus::Completed,
            None,
        )
        .await
        .unwrap();
    assert_eq!(
        stage(&run(None).await.unwrap(), "global_context_index").status,
        StageStatus::Completed,
        "another improve is a change"
    );
}

// ---------------------------------------------------------------------------
// The `memify_pipeline` run each memify-backed stage records (SDK-1694 F6).
// ---------------------------------------------------------------------------

/// Each memify-backed stage that completes records one `memify_pipeline`
/// run — a `STARTED` row, then a `COMPLETED` one — under the
/// `pipeline_run_id` its `run` reports, on the run's dataset, as the
/// triggering user (Python `run_memify_tasks` → `run_tasks`). The terminal
/// rows name the improve operation as their parent, so leaving the operation
/// out of the change check leaves out exactly those runs.
#[tokio::test]
async fn memify_stages_record_the_run_they_report() {
    use cognee::api::improve::MEMIFY_PIPELINE_NAME;
    use cognee_database::{PipelineRunStatus, RelationalDb};
    let h = make_harness().await;
    let config = CognifyConfig::default();
    let session_id = "memify_rows_session";
    let mut p = params(
        &h,
        &config,
        "ds_memify_rows",
        Some(vec![session_id.to_string()]),
        schema_llm(false),
    );
    let owner = p.owner_id;
    let dataset_id = create_dataset(&h, "ds_memify_rows", owner).await;
    p.dataset_id = Some(dataset_id);
    p.build_global_context_index = Some(true);
    seed_qa(&h, owner, session_id).await;
    h.session_manager
        .add_agent_trace_step(
            &owner.to_string(),
            Some(session_id),
            "search",
            "success",
            "",
            "",
            serde_json::json!({}),
            None,
            "",
            false,
        )
        .await
        .unwrap();
    let before = chrono::Utc::now() - chrono::Duration::seconds(1);
    let r = improve(p).await.unwrap();

    let runs = Arc::clone(&h.db).pipeline_runs();
    let rows = runs.list_recent(Some(dataset_id), 1000).await.unwrap();
    let memify_stages = [
        "feedback_weights",
        "persist_session_qa",
        "persist_agent_traces",
        "global_context_index",
    ];
    for name in memify_stages {
        let s = stage(&r, name);
        assert_eq!(s.status, StageStatus::Completed, "{s:?}");
        let run = s
            .run
            .as_ref()
            .unwrap_or_else(|| panic!("{name} has no run"));
        let latest = runs
            .get_pipeline_run(run.pipeline_run_id)
            .await
            .unwrap()
            .unwrap_or_else(|| panic!("{name}'s run id names no row"));
        assert_eq!(latest.pipeline_name, MEMIFY_PIPELINE_NAME, "{name}");
        assert_eq!(latest.status, PipelineRunStatus::Completed, "{name}");
        assert_eq!(latest.dataset_id, Some(dataset_id), "{name}");
        assert_eq!(latest.user_id, Some(owner), "{name}");
        let statuses: Vec<PipelineRunStatus> = rows
            .iter()
            .filter(|row| row.pipeline_run_id == run.pipeline_run_id)
            .map(|row| row.status.clone())
            .collect();
        assert_eq!(statuses.len(), 2, "{name}: {statuses:?}");
        assert!(
            statuses.contains(&PipelineRunStatus::Started)
                && statuses.contains(&PipelineRunStatus::Completed),
            "{name}: {statuses:?}"
        );
        // Only the terminal row names the improve operation as its parent.
        let parents: Vec<_> = run_rows(&h, run.pipeline_run_id)
            .await
            .into_iter()
            .map(|(status, parent)| (status, parent.is_some()))
            .collect();
        assert_eq!(
            parents,
            [(RowStatus::Started, false), (RowStatus::Completed, true)],
            "{name}"
        );
    }
    // The stages that run no memify pipeline in Python record none.
    let memify_rows = rows
        .iter()
        .filter(|row| row.pipeline_name == MEMIFY_PIPELINE_NAME)
        .count();
    assert_eq!(memify_rows, 2 * memify_stages.len());

    // The improve operation row carries the parent id the memify runs name.
    let operation = runs
        .get_pipeline_run_by_dataset(dataset_id, IMPROVE_WRITE_PIPELINE_NAME)
        .await
        .unwrap()
        .expect("the run records its improve operation");
    let all = runs
        .count_runs_created_after(before, Some(dataset_id), &[], &[])
        .await
        .unwrap();
    let without_operation = runs
        .count_runs_created_after(before, Some(dataset_id), &[], &[operation.pipeline_run_id])
        .await
        .unwrap();
    assert_eq!(
        all - without_operation,
        u64::try_from(memify_rows + 1).unwrap(),
        "the operation's own row and every memify row it started"
    );
    for name in memify_stages {
        let run_id = stage(&r, name).run.as_ref().unwrap().pipeline_run_id;
        let terminal_parent = run_rows(&h, run_id).await.last().unwrap().1;
        assert_eq!(terminal_parent, Some(operation.pipeline_run_id), "{name}");
    }
}

/// `(status, parent_operation_id)` of every row of `run_id`, the `STARTED`
/// row first (two rows may share a timestamp). The repository's read model
/// does not carry the parent, so this reads the table.
async fn run_rows(h: &Harness, run_id: Uuid) -> Vec<(RowStatus, Option<Uuid>)> {
    use cognee_database::entities::pipeline_run;
    use cognee_database::uuid_hex;
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
    let mut rows: Vec<_> = pipeline_run::Entity::find()
        .filter(pipeline_run::Column::PipelineRunId.eq(uuid_hex::to_hex(run_id)))
        .all(&*h.db)
        .await
        .unwrap()
        .into_iter()
        .map(|row| {
            let parent = uuid_hex::from_hex_opt(row.parent_operation_id.as_deref()).unwrap();
            (row.status, parent)
        })
        .collect();
    rows.sort_by_key(|(status, _)| *status != RowStatus::Started);
    rows
}

/// A dataset the run creates mid-run (judgement call 3 of F6):
/// `feedback_weights` runs before anything creates it, so it records no
/// memify run and reports `run: null`; `persist_session_qa` creates it and
/// records both rows of its run once it exists, under the run id it reports.
/// The `STARTED` row names no parent and the `COMPLETED` row names the
/// improve operation (Python `run_tasks.py:379-389, 404-430`).
#[tokio::test]
async fn a_memify_run_on_a_dataset_created_mid_run_records_both_rows() {
    use cognee::api::improve::MEMIFY_PIPELINE_NAME;
    use cognee_database::RelationalDb;
    let h = make_harness().await;
    let config = CognifyConfig::default();
    let session_id = "memify_late_session";
    let p = params(
        &h,
        &config,
        "ds_memify_late",
        Some(vec![session_id.to_string()]),
        schema_llm(false),
    );
    let owner = p.owner_id;
    seed_qa(&h, owner, session_id).await;
    assert!(
        IngestDb::get_dataset_by_name_in_tenant(&*h.db, "ds_memify_late", owner, None)
            .await
            .unwrap()
            .is_none(),
        "the dataset does not exist before the run"
    );
    let r = improve(p).await.unwrap();

    let dataset_id = IngestDb::get_dataset_by_name_in_tenant(&*h.db, "ds_memify_late", owner, None)
        .await
        .unwrap()
        .expect("persist_session_qa created the dataset")
        .id;
    let feedback = stage(&r, "feedback_weights");
    assert_eq!(feedback.status, StageStatus::Completed, "{feedback:?}");
    assert!(feedback.run.is_none(), "no dataset, no run: {feedback:?}");

    let persist = stage(&r, "persist_session_qa");
    assert_eq!(persist.status, StageStatus::Completed, "{persist:?}");
    let run = persist
        .run
        .as_ref()
        .expect("persist_session_qa reports its run");
    assert_eq!(run.dataset_id, dataset_id);

    let runs = Arc::clone(&h.db).pipeline_runs();
    let operation = runs
        .get_pipeline_run_by_dataset(dataset_id, IMPROVE_WRITE_PIPELINE_NAME)
        .await
        .unwrap()
        .expect("the run records its improve operation")
        .pipeline_run_id;
    assert_eq!(
        run_rows(&h, run.pipeline_run_id).await,
        [
            (RowStatus::Started, None),
            (RowStatus::Completed, Some(operation)),
        ]
    );
    let latest = runs
        .get_pipeline_run(run.pipeline_run_id)
        .await
        .unwrap()
        .expect("the run id names rows");
    assert_eq!(latest.pipeline_name, MEMIFY_PIPELINE_NAME);
    assert_eq!(latest.dataset_id, Some(dataset_id));

    // The only memify rows anywhere are persist_session_qa's two:
    // feedback_weights wrote none, on any dataset.
    let memify_rows = runs
        .list_recent(None, 1000)
        .await
        .unwrap()
        .into_iter()
        .filter(|row| row.pipeline_name == MEMIFY_PIPELINE_NAME)
        .count();
    assert_eq!(memify_rows, 2);
}

/// A memify-backed stage that errors closes its run as `ERRORED`, with the
/// error, and reports no `run` (Python `log_pipeline_run_error`).
#[tokio::test]
async fn an_errored_memify_stage_records_an_errored_run() {
    use cognee::api::improve::MEMIFY_PIPELINE_NAME;
    use cognee_database::{PipelineRunStatus, RelationalDb};
    let h = make_harness().await;
    let config = CognifyConfig::default();
    let owner = Uuid::new_v4();
    let dataset_id = create_dataset(&h, "ds_memify_errored", owner).await;
    seed_document(&h, dataset_id, owner, "Alice").await;
    h.vector_db.set_index_error("boom");
    let mut p = params(&h, &config, "ds_memify_errored", None, mock_llm());
    p.owner_id = owner;
    p.build_global_context_index = Some(true);
    let r = improve(p).await.unwrap();
    let gci = stage(&r, "global_context_index");
    assert_eq!(gci.status, StageStatus::Errored, "{gci:?}");
    assert!(gci.run.is_none());

    let rows = Arc::clone(&h.db)
        .pipeline_runs()
        .list_recent(Some(dataset_id), 100)
        .await
        .unwrap();
    let memify: Vec<_> = rows
        .iter()
        .filter(|row| row.pipeline_name == MEMIFY_PIPELINE_NAME)
        .collect();
    assert_eq!(memify.len(), 2, "{memify:?}");
    let errored = memify
        .iter()
        .find(|row| row.status == PipelineRunStatus::Errored)
        .expect("an ERRORED row");
    let error = errored.run_info.as_ref().unwrap()["error"]
        .as_str()
        .unwrap();
    assert!(error.contains("global context index failed"), "{error}");
}

/// Python's rerun rule for `global_context_index`: its change check counts
/// every run since the stamp except the stamped operation's own runs. An
/// improve without sessions runs no other memify stage, so a rerun reports
/// `already_completed` though the index build itself recorded a run; an
/// improve with `session_ids` runs `feedback_weights`, whose run (a later
/// operation's) counts, so the rerun rebuilds, as in Python
/// (`GlobalContextIndexStage.run`, `watermarks.py:128-143`).
#[tokio::test]
async fn global_context_index_reruns_after_sessions_and_not_without() {
    let h = make_harness().await;
    let config = CognifyConfig::default();
    let owner = Uuid::new_v4();
    create_dataset(&h, "ds_gci_rerun", owner).await;
    let run = |sessions: Option<Vec<String>>| {
        let mut p = params(&h, &config, "ds_gci_rerun", sessions, mock_llm());
        p.owner_id = owner;
        p.build_global_context_index = Some(true);
        improve(p)
    };
    let gci = |r: &ImproveResult| stage(r, "global_context_index").status;
    let sessions = || Some(vec!["gci_rerun_session".to_string()]);

    assert_eq!(gci(&run(None).await.unwrap()), StageStatus::Completed);
    assert_eq!(
        gci(&run(None).await.unwrap()),
        StageStatus::AlreadyCompleted,
        "the index build's own run is not a change"
    );

    let first = run(sessions()).await.unwrap();
    assert_eq!(
        stage(&first, "feedback_weights").status,
        StageStatus::Completed
    );
    assert!(stage(&first, "feedback_weights").run.is_some());
    assert_eq!(gci(&first), StageStatus::Completed, "feedback_weights ran");
    let second = run(sessions()).await.unwrap();
    assert_eq!(
        gci(&second),
        StageStatus::Completed,
        "this run's feedback_weights run is a change since the last stamp"
    );
    assert_eq!(
        gci(&run(None).await.unwrap()),
        StageStatus::AlreadyCompleted,
        "the stamped run's own feedback_weights run is not"
    );
}

/// A run that ends errored saves no stamp, so the next run builds again.
#[tokio::test]
async fn an_errored_run_does_not_stamp_the_stage() {
    let h = make_harness().await;
    let config = CognifyConfig::default();
    let owner = Uuid::new_v4();
    let dataset_id = create_dataset(&h, "ds_watermark_err", owner).await;

    // A failed vector write fails the build.
    seed_document(&h, dataset_id, owner, "Alice").await;
    h.vector_db.set_index_error("boom");
    let mut p = params(&h, &config, "ds_watermark_err", None, mock_llm());
    p.owner_id = owner;
    p.build_global_context_index = Some(true);
    let r = improve(p).await.unwrap();
    assert_eq!(
        stage(&r, "global_context_index").status,
        StageStatus::Errored
    );
    assert_eq!(r.status(), ImproveStatus::Errored);
    assert!(
        stamp_of(&h, dataset_id).await.is_none(),
        "an errored run saves no stamp"
    );
}

// ---------------------------------------------------------------------------
// The waiting dataset lock and session claim (Python `test_improve_queue.py`).
// ---------------------------------------------------------------------------

const SHORT: std::time::Duration = std::time::Duration::from_millis(200);
const LONG: std::time::Duration = std::time::Duration::from_secs(60);

fn locked_add_pipeline(h: &Harness, locks: &Arc<DatasetLocks>) -> AddPipeline {
    let ingest_db: Arc<dyn IngestDb> = h.db.clone();
    AddPipeline::new(Arc::clone(&h.storage), ingest_db)
        .with_thread_pool(Arc::new(
            cognee::core::RayonThreadPool::with_default_threads().unwrap(),
        ))
        .with_graph_db(h.graph_db.clone() as Arc<dyn cognee_graph::GraphDBTrait>)
        .with_vector_db(h.vector_db.clone() as Arc<dyn cognee_vector::VectorDB>)
        .with_database(h.db.clone())
        .with_dataset_locks(Arc::clone(locks))
}

/// An improve on a dataset another run holds waits, then runs every stage —
/// whether it targets another session, the same one, or none
/// (`test_an_overlapping_improve_waits_then_runs_every_stage`).
#[tokio::test]
async fn an_overlapping_improve_waits_then_runs_every_stage() {
    for sessions in [Some(vec!["queue_other".to_string()]), None] {
        let h = make_harness().await;
        let config = CognifyConfig::default();
        let locks = Arc::new(DatasetLocks::new());
        let owner = Uuid::new_v4();
        let dataset_id = create_dataset(&h, "ds_queue", owner).await;
        let holder = locks.lock(dataset_id).await;

        let mut p = params(&h, &config, "ds_queue", sessions.clone(), mock_llm());
        p.owner_id = owner;
        p.dataset_locks = Some(Arc::clone(&locks));
        let run = improve(p);
        tokio::pin!(run);
        assert!(
            tokio::time::timeout(SHORT, &mut run).await.is_err(),
            "{sessions:?}: the run waits for the dataset"
        );

        drop(holder);
        let r = tokio::time::timeout(LONG, run).await.unwrap().unwrap();
        assert_eq!(r.stages.len(), DEFAULT_STAGES.len());
        assert_eq!(r.dataset_id, Some(dataset_id));
    }
}

/// A dataset that does not exist yet is held by the identity an `add` of it
/// would lock.
#[tokio::test]
async fn an_improve_of_a_new_dataset_holds_its_identity() {
    let h = make_harness().await;
    let config = CognifyConfig::default();
    let locks = Arc::new(DatasetLocks::new());
    let owner = Uuid::new_v4();
    let holder = locks
        .lock(cognee_ingestion::generate_dataset_id(
            "ds_new_queue",
            owner,
            None,
        ))
        .await;
    let mut p = params(&h, &config, "ds_new_queue", None, mock_llm());
    p.owner_id = owner;
    p.dataset_locks = Some(Arc::clone(&locks));
    let run = improve(p);
    tokio::pin!(run);
    assert!(tokio::time::timeout(SHORT, &mut run).await.is_err());
    drop(holder);
    tokio::time::timeout(LONG, run).await.unwrap().unwrap();
}

/// `test_improves_on_different_datasets_do_not_wait`.
#[tokio::test]
async fn improves_on_different_datasets_do_not_wait() {
    let h = make_harness().await;
    let config = CognifyConfig::default();
    let locks = Arc::new(DatasetLocks::new());
    let owner = Uuid::new_v4();
    let held = create_dataset(&h, "ds_held", owner).await;
    create_dataset(&h, "ds_free", owner).await;
    let _holder = locks.lock(held).await;

    let mut p = params(&h, &config, "ds_free", None, mock_llm());
    p.owner_id = owner;
    p.dataset_locks = Some(Arc::clone(&locks));
    let r = tokio::time::timeout(LONG, improve(p))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(r.stages.len(), DEFAULT_STAGES.len());
}

/// A run queued behind the dataset is let in when the run ahead of it is
/// cancelled while it waits for a session
/// (`test_a_cancelled_holder_lets_the_next_improve_run`).
#[tokio::test]
async fn a_cancelled_run_lets_the_next_improve_run() {
    let h = make_harness().await;
    let config = CognifyConfig::default();
    let locks = Arc::new(DatasetLocks::new());
    let owner = Uuid::new_v4();
    let dataset = create_dataset(&h, "ds_cancel", owner).await;
    // The first run takes the dataset, then waits on a session someone holds.
    let _session = cognee_session::acquire_improve_lock_many(cognee_session::improve_lock_keys(
        ["cancel_held"],
        &owner.to_string(),
    ))
    .await;

    let mut first = params(
        &h,
        &config,
        "ds_cancel",
        Some(vec!["cancel_held".to_string()]),
        mock_llm(),
    );
    first.owner_id = owner;
    first.dataset_locks = Some(Arc::clone(&locks));
    // Boxed so that dropping it drops the run itself.
    let mut first = Box::pin(improve(first));
    // Polled until it holds the dataset (the registry's lock no longer comes
    // free): a future only progresses while polled, and on a loaded machine
    // one slice may not reach the hold.
    let deadline = std::time::Instant::now() + LONG;
    loop {
        assert!(tokio::time::timeout(SHORT, &mut first).await.is_err());
        if tokio::time::timeout(SHORT, locks.lock(dataset))
            .await
            .is_err()
        {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the first run never took the dataset"
        );
    }

    let mut second = params(&h, &config, "ds_cancel", None, mock_llm());
    second.owner_id = owner;
    second.dataset_locks = Some(Arc::clone(&locks));
    let second = improve(second);
    tokio::pin!(second);
    assert!(
        tokio::time::timeout(SHORT, &mut second).await.is_err(),
        "the second run queues behind the first on the dataset"
    );

    // Cancelling the first releases the dataset it held.
    drop(first);
    let r = tokio::time::timeout(LONG, second).await.unwrap().unwrap();
    assert_eq!(r.stages.len(), DEFAULT_STAGES.len());
}

/// The stages' `add` calls re-enter the dataset lock the run holds — through
/// the registry named on the params, and through the add pipeline's own when
/// none is named — instead of waiting on it forever.
#[tokio::test]
async fn the_stage_adds_ride_on_the_run_dataset_hold() {
    for name_the_registry in [true, false] {
        let h = make_harness().await;
        let config = CognifyConfig::default();
        let locks = Arc::new(DatasetLocks::new());
        let pipeline = locked_add_pipeline(&h, &locks);
        let session_id = format!("reentrant_session_{name_the_registry}");
        let mut p = params(
            &h,
            &config,
            "ds_reentrant",
            Some(vec![session_id.clone()]),
            schema_llm(false),
        );
        p.add_pipeline = Some(&pipeline);
        if name_the_registry {
            p.dataset_locks = Some(Arc::clone(&locks));
        }
        seed_qa(&h, p.owner_id, &session_id).await;
        let r = tokio::time::timeout(LONG, improve(p))
            .await
            .expect("a stage add must not wait on the run's own hold")
            .unwrap();
        let persist = stage(&r, "persist_session_qa");
        assert_eq!(persist.status, StageStatus::Completed, "{persist:?}");
        assert_eq!(persist.counts.get("sessions_persisted"), Some(&1));
        assert!(r.dataset_id.is_some(), "the stage created the dataset");
    }
}

/// Python `test_improve_queue.py` "background improve returns at once and
/// runs after the holder": a session remember's improve is launched detached
/// and returns at once, waits for the dataset's holder in the process-wide
/// registry, then runs.
#[tokio::test]
async fn a_background_improve_returns_at_once_and_runs_after_the_holder() {
    let h = make_harness().await;
    let owner = Uuid::new_v4();
    let dataset_id = create_dataset(&h, "ds_bg_queue", owner).await;
    seed_qa(&h, owner, "bg_queue").await;
    let holder = DatasetLocks::global().lock(dataset_id).await;

    let launch = cognee::api::launch_session_auto_improve(cognee::api::SessionAutoImprove {
        dataset_name: "ds_bg_queue".to_string(),
        dataset_id: Some(dataset_id),
        session_id: "bg_queue".to_string(),
        owner_id: owner,
        tenant_id: None,
        self_improvement: true,
        improve_config: Some(ImproveConfig::default()),
        personalization: cognee::search::PreferenceConfig::default(),
        auto_feedback: false,
        llm: mock_llm(),
        storage: Arc::clone(&h.storage),
        graph_db: h.graph_db.clone() as Arc<_>,
        vector_db: h.vector_db.clone() as Arc<_>,
        embedding_engine: h.embedding_engine.clone() as Arc<_>,
        ontology_resolver: Arc::clone(&h.ontology),
        db: Some(h.db.clone()),
        session_store: Some(Arc::clone(&h.session_store)),
        session_manager: Some(Arc::clone(&h.session_manager)),
        add_pipeline: Arc::new(locked_add_pipeline(&h, &DatasetLocks::global())),
        cognify_config: Arc::new(CognifyConfig::default()),
    });
    let launch = tokio::time::timeout(SHORT, launch)
        .await
        .expect("the launch returns at once");
    assert!(launch.launched);
    assert!(
        !cognee::wait_for_background_tasks(Some(SHORT)).await,
        "the improve waits for the holder"
    );
    let rows = |h: &Harness| {
        let db = Arc::clone(&h.db);
        async move {
            cognee_database::DeleteDb::get_dataset_data(&*db, dataset_id)
                .await
                .unwrap()
                .len()
        }
    };
    assert_eq!(rows(&h).await, 0, "nothing ran while the dataset was held");

    drop(holder);
    assert!(cognee::wait_for_background_tasks(Some(LONG)).await);
    assert!(
        rows(&h).await > 0,
        "after the holder, the improve persisted the session's Q&A"
    );
}
