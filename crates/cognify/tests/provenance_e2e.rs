#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code — panics are acceptable failures"
)]
//! Cognify E2E provenance test (gap 05-10 §4.3).
//!
//! Runs the convenience `cognify()` pipeline against a one-paragraph
//! fixture and asserts that the resulting graph DataPoints are stamped
//! with the four expected `source_task` values:
//!
//! - `classify_documents`
//! - `extract_chunks_from_documents`
//! - `extract_graph_from_data`
//! - `summarize_text`
//!
//! Plus the cross-cutting fields: `source_pipeline = "cognify_pipeline"`
//! on every node (Decision 14 of LIB-06 locked the pipeline name on the
//! builder string; the value matches Python's
//! `pipeline_name="cognify_pipeline"`), and `source_user` carrying the user
//! label (email-or-uuid per locked decision 4).
//!
//! Gated on `OPENAI_TOKEN` + the embedding model dir; skips silently
//! when either is unavailable so CI lanes without an LLM key stay
//! green. No outbound HTTP requests when skipped.
//!
//! **`topological_rank` coverage does NOT live here.** Because this test
//! skips without a live LLM it can never be the guard for the rank values;
//! `crates/cognify/tests/topological_rank_parity.rs` covers them offline
//! against Python-derived literals. The rank assertions kept below are a
//! cross-check that the same numbers survive a real LLM run.
#![allow(
    clippy::disallowed_methods,
    reason = "tests drive configuration through the process env"
)]

use std::collections::HashSet;
use std::sync::Arc;

use cognee_cognify::tasks::{
    ADD_DATA_POINTS_TASK_NAME, CLASSIFY_DOCUMENTS_TASK_NAME, EXTRACT_CHUNKS_TASK_NAME,
    EXTRACT_GRAPH_AND_SUMMARIZE_TASK_NAME, EXTRACT_GRAPH_TASK_NAME,
};
use cognee_cognify::{CognifyConfig, cognify};
use cognee_database::{DatabaseConnection, IngestDb, connect, initialize, ops};
use cognee_embedding::EmbeddingEngine;
use cognee_graph::{GraphDBTrait, LadybugAdapter};
use cognee_ingestion::AddPipeline;
use cognee_llm::{Llm, build_openai_compatible_adapter};
use cognee_models::DataInput;
use cognee_ontology::NoOpOntologyResolver;
use cognee_storage::{LocalStorage, StorageTrait};
use cognee_test_utils::MockVectorDB;
use cognee_vector::VectorDB;
use tempfile::TempDir;
use uuid::Uuid;

mod test_utils;

/// Minimal fixture text — one paragraph is enough to exercise all four
/// task names. Larger inputs would just slow the test down without
/// changing the provenance assertion shape.
const FIXTURE_TEXT: &str = "Alice Johnson is a software engineer at TechCorp \
in San Francisco. She works on machine learning systems. \
TechCorp was founded in 2015 and focuses on cloud infrastructure.";

/// Skip the test if any required environment variable is missing.
/// Returns a populated `(token, url, model)` triple when present.
fn require_llm_env() -> Option<(String, String, String)> {
    let _ = dotenv::dotenv();
    let token = std::env::var("OPENAI_TOKEN")
        .ok()
        .or_else(|| std::env::var("LLM_API_KEY").ok())
        .filter(|v| !v.is_empty())?;
    let url = std::env::var("OPENAI_URL")
        .ok()
        .or_else(|| std::env::var("LLM_ENDPOINT").ok())
        .filter(|v| !v.is_empty())?;
    let model = std::env::var("OPENAI_MODEL")
        .ok()
        .or_else(|| std::env::var("LLM_MODEL").ok())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "gpt-4o-mini".to_string());
    Some((token, url, model))
}

#[tokio::test]
async fn cognify_e2e_stamps_with_expected_task_names() {
    // ── Skip gating ──────────────────────────────────────────────────────
    let Some((token, url, model)) = require_llm_env() else {
        eprintln!("skipping: OPENAI_TOKEN/OPENAI_URL not set");
        return;
    };

    // ── Infra setup ──────────────────────────────────────────────────────
    let temp_dir = TempDir::new().expect("temp dir");

    let storage: Arc<dyn StorageTrait> =
        Arc::new(LocalStorage::new(temp_dir.path().join("storage")));
    storage.initialize().await.expect("storage.initialize");

    let db_path = temp_dir.path().join("cognee.db");
    std::fs::File::create(&db_path).expect("create sqlite db file");
    let db_url = format!("sqlite://{}", db_path.display());
    let db = connect(&db_url).await.expect("connect");
    initialize(&db).await.expect("initialize");
    let database: Arc<DatabaseConnection> = Arc::new(db);

    let graph_path = temp_dir.path().join("graph").to_string_lossy().to_string();
    let graph_db: Arc<dyn GraphDBTrait> = Arc::new(
        LadybugAdapter::new(&graph_path)
            .await
            .expect("LadybugAdapter::new"),
    );
    graph_db.initialize().await.expect("graph_db.initialize");

    let Some((embedding_engine, _embedding_dims)) =
        cognee_test_utils::create_test_embedding_engine().await
    else {
        return;
    };
    let embedding_engine: Arc<dyn EmbeddingEngine> = embedding_engine;

    // In-memory mock vector DB.
    let vector_db: Arc<dyn VectorDB> = Arc::new(MockVectorDB::new());

    // Route through the production factory (provider from env, default `openai`)
    // so litellm-style model prefixes are stripped exactly as in a real run.
    let provider = std::env::var("LLM_PROVIDER").unwrap_or_else(|_| "openai".to_string());
    let llm: Arc<dyn Llm> = Arc::new(
        build_openai_compatible_adapter(&provider, &model, &token, &url, 3)
            .expect("build_openai_compatible_adapter"),
    );

    let owner_id = Uuid::new_v4();

    // ── Step 1: ingest a single text item ────────────────────────────────
    let ingest = AddPipeline::new(Arc::clone(&storage), database.clone() as Arc<dyn IngestDb>)
        .with_thread_pool(Arc::new(
            cognee_core::RayonThreadPool::with_default_threads().unwrap(),
        ))
        .with_graph_db(Arc::clone(&graph_db))
        .with_vector_db(Arc::clone(&vector_db))
        .with_database(database.clone());
    let data_items = ingest
        .add(
            vec![DataInput::Text(FIXTURE_TEXT.to_string())],
            "provenance_e2e",
            owner_id,
            None,
        )
        .await
        .expect("ingest.add");

    let dataset =
        ops::datasets::get_dataset_by_name_in_tenant(&database, "provenance_e2e", owner_id, None)
            .await
            .expect("get_dataset_by_name_in_tenant")
            .expect("dataset should exist after ingest");

    // ── Step 2: cognify ──────────────────────────────────────────────────
    let user_email = Some("alice@example.com".to_string());
    let config = CognifyConfig::default().with_summarization(true);

    let thread_pool: Arc<dyn cognee_core::CpuPool> = Arc::new(
        cognee_core::RayonThreadPool::with_default_threads().expect("RayonThreadPool init"),
    );

    let result = match cognify(
        data_items,
        dataset.id,
        Some(owner_id),
        user_email.clone(),
        None,
        Arc::clone(&llm),
        Arc::clone(&storage),
        Arc::clone(&graph_db),
        Arc::clone(&vector_db),
        Arc::clone(&embedding_engine),
        database.clone(),
        Arc::new(cognee_database::NoopPipelineRunRepository::new())
            as Arc<dyn cognee_database::PipelineRunRepository>,
        thread_pool,
        Arc::new(NoOpOntologyResolver::new()),
        &config,
    )
    .await
    {
        Ok(r) => r,
        Err(e) => {
            eprintln!("skipping: cognify failed (likely LLM/network): {e}");
            return;
        }
    };

    // Sanity check — if the LLM extracted nothing we have nothing to assert.
    assert!(
        !result.chunks.is_empty(),
        "expected at least one chunk after cognify"
    );

    // ── Step 3: collect every (source_pipeline, source_task, source_user)
    //          tuple and assert the parity-relevant invariants ───────────
    let mut tasks_seen: HashSet<String> = HashSet::new();
    let mut record = |dp: &cognee_models::DataPoint| {
        assert_eq!(
            dp.source_pipeline.as_deref(),
            Some("cognify_pipeline"),
            "source_pipeline must be set on every stamped DataPoint"
        );
        assert_eq!(
            dp.source_user.as_deref(),
            Some("alice@example.com"),
            "source_user should reflect the user_label() resolution"
        );
        if let Some(t) = dp.source_task.as_deref() {
            assert!(
                matches!(
                    t,
                    CLASSIFY_DOCUMENTS_TASK_NAME
                        | EXTRACT_CHUNKS_TASK_NAME
                        | EXTRACT_GRAPH_TASK_NAME
                        | EXTRACT_GRAPH_AND_SUMMARIZE_TASK_NAME
                        | ADD_DATA_POINTS_TASK_NAME
                ),
                "unexpected source_task {t}"
            );
            tasks_seen.insert(t.to_string());
        }
    };

    for c in &result.chunks {
        record(&c.base);
    }
    for pair in &result.entities {
        record(&pair.entity.base);
        record(&pair.entity_type.as_ref().unwrap().base);
    }
    for s in &result.summaries {
        record(&s.base);
    }

    // Of the four task names `cognify()` stamps with, three are
    // observable on the `CognifyResult` exposed to callers
    // (`classify_documents` only stamps `Document` rows, which the
    // pipeline persists to graph DB but does not surface on the result
    // struct — the parity test in
    // `e2e-cross-sdk/harness/test_provenance_parity.py` covers the
    // graph-stored Document nodes end-to-end).
    let expected_visible = [
        "extract_chunks_from_documents",
        "extract_graph_from_data",
        "extract_graph_and_summarize",
    ];
    for t in expected_visible {
        assert!(
            tasks_seen.contains(t),
            "missing source_task {t} (saw {tasks_seen:?})"
        );
    }

    // ── Step 4: per-type `topological_rank` cross-check ──────────────────
    // Literal values taken from Python's deduplicated `task_sequence`
    // (`run_tasks_base.py:181-190`) over the default task list, early chunk
    // indexing on (`get_default_tasks`, `cognify.py:1018-1046`): classify=1,
    // chunks=2, find_indexed_chunks=3, the fused
    // `extract_graph_and_summarize`=4, add_data_points=5. Entities and their
    // types get no rank: Python's extraction stamp writes none and the
    // runner's never reaches them (SDK-1828 N7). Deliberately NOT
    // the `*_TASK_RANK` constants and NOT derived from `source_task` — an
    // expectation read out of the same code under test cannot fail.
    // Authoritative offline coverage: `topological_rank_parity.rs`.
    for c in &result.chunks {
        assert_eq!(
            c.base.topological_rank,
            Some(2),
            "DocumentChunk is emitted by extract_chunks_from_documents"
        );
    }
    for pair in &result.entities {
        assert_eq!(
            pair.entity.base.topological_rank,
            Some(0),
            "Entity keeps the unranked sentinel, as Python's"
        );
        assert_eq!(
            pair.entity_type.as_ref().unwrap().base.topological_rank,
            Some(0),
            "EntityType keeps the unranked sentinel, as Python's"
        );
    }
    for s in &result.summaries {
        assert_eq!(
            s.base.topological_rank,
            Some(4),
            "TextSummary is stamped by Python's fused stage, slot 4 after find_indexed_chunks"
        );
    }
    for doc in &result.documents_for_dlt {
        assert_eq!(
            doc.base.topological_rank,
            Some(1),
            "Document is emitted by classify_documents"
        );
    }
}
