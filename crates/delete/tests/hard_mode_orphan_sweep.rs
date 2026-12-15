#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code — panics are acceptable failures"
)]
//! Integration test: Hard-mode delete sweeps orphan entities from the graph.
//!
//! Ingests two documents with a shared entity ("TechCorp"), cognifies both,
//! then deletes one via `DeleteScope::Data` + `DeleteMode::Hard`. Verifies:
//! - Hard mode keeps a degree-one entity and type another document's ledger
//!   row claims, and sweeps a planted pair no row names (SDK-1694 O9)
//! - Graph node count decreased but is NOT empty (shared-entity doc survives)
//! - At least one data item was deleted
//!
//! Required environment variables (set by `scripts/run_tests_with_openai.sh`):
//!   OPENAI_URL, OPENAI_TOKEN, OPENAI_MODEL,
//!   COGNEE_E2E_EMBED_MODEL_PATH, COGNEE_E2E_TOKENIZER_PATH
//!
//! Run with: cargo test --package cognee-delete --test it hard_mode_orphan_sweep::
#![allow(
    clippy::disallowed_methods,
    reason = "tests drive configuration through the process env"
)]

use std::sync::Arc;

use cognee_cognify::{CognifyConfig, cognify};
use cognee_database::{DatabaseConnection, DeleteDb, IngestDb, connect, initialize, ops};
use cognee_delete::{DeleteMode, DeleteRequest, DeleteScope, DeleteService};
use cognee_embedding::{EmbeddingEngine, MockEmbeddingEngine};
use cognee_graph::{GraphDBTrait, LadybugAdapter};
use cognee_ingestion::AddPipeline;
use cognee_llm::Llm;
use cognee_llm::mock::{MissPolicy, RecordingLlm, ReplayLlm};
use cognee_models::DataInput;
use cognee_ontology::NoOpOntologyResolver;
use cognee_storage::{LocalStorage, StorageTrait};
use cognee_test_utils::{MockVectorDB, fail_loudly_in_cassette_mode};
use cognee_vector::VectorDB;
use tempfile::TempDir;
use uuid::Uuid;

/// LLM for this test: offline replay when `COGNEE_TEST_REPLAY=1` (MissPolicy::Error
/// so a stale cassette fails loudly), recording when `COGNEE_RECORD_LLM=1`, else
/// the real adapter. Mirrors crates/cognify/tests/test_utils.rs (Approach E); the
/// delete crate has no shared test_utils module, so it is inlined here.
///
/// Returns `None` when neither replay nor live credentials are available, so the
/// caller skips rather than panicking — see
/// `cognee_test_utils::create_openai_adapter_if_available`, which also replaces
/// the hand-rolled `build_openai_compatible_adapter` call this used to make.
/// That copy additionally `require_env`-ed `OPENAI_MODEL`, so it panicked on a
/// machine that set an endpoint and key but no model; the shared helper defaults
/// the model instead.
fn create_llm_from_env(cassette_name: &str) -> Option<Arc<dyn Llm>> {
    let cassette = format!(
        "{}/tests/fixtures/cassettes/{cassette_name}.json",
        env!("CARGO_MANIFEST_DIR")
    );
    if std::env::var("COGNEE_TEST_REPLAY").is_ok_and(|v| !v.is_empty()) {
        return Some(Arc::new(
            ReplayLlm::from_path(&cassette)
                .unwrap_or_else(|e| panic!("❌ Failed to load cassette {cassette}: {e}"))
                .with_miss_policy(MissPolicy::Error),
        ));
    }
    let adapter: Arc<dyn Llm> = cognee_test_utils::create_openai_adapter_if_available()?;
    if std::env::var("COGNEE_RECORD_LLM").is_ok_and(|v| !v.is_empty()) {
        return Some(Arc::new(RecordingLlm::new(adapter, cassette)));
    }
    Some(adapter)
}

/// Build full infrastructure: storage, database, graph, vector, embedding, LLM.
/// Returns `Some` with all components needed for add -> cognify -> delete,
/// or `None` if the embedding engine could not be initialised (test will skip).
async fn setup_infrastructure(
    temp_dir: &TempDir,
) -> Option<(
    Arc<dyn StorageTrait>,
    Arc<DatabaseConnection>,
    Arc<dyn GraphDBTrait>,
    Arc<dyn VectorDB>,
    Arc<dyn EmbeddingEngine>,
    Arc<dyn Llm>,
)> {
    // Deterministic in-process embeddings (no model/API needed); the delete
    // assertions are structural (node counts), not semantic.
    let embedding_engine: Arc<dyn EmbeddingEngine> =
        Arc::new(MockEmbeddingEngine::deterministic(384));

    // Local file storage
    let storage: Arc<dyn StorageTrait> =
        Arc::new(LocalStorage::new(temp_dir.path().join("storage")));
    storage.initialize().await.expect("storage.initialize");

    // SQLite metadata database
    let db_path = temp_dir.path().join("cognee.db");
    std::fs::File::create(&db_path).expect("create sqlite db file");
    let db_url = format!("sqlite://{}", db_path.display());
    let db = connect(&db_url).await.expect("connect");
    initialize(&db).await.expect("initialize");
    let database: Arc<DatabaseConnection> = Arc::new(db);

    // Ladybug graph database
    let graph_path = temp_dir.path().join("graph").to_string_lossy().to_string();
    let graph_db: Arc<dyn GraphDBTrait> = Arc::new(
        LadybugAdapter::new(&graph_path)
            .await
            .expect("LadybugAdapter::new"),
    );
    graph_db.initialize().await.expect("graph_db.initialize");

    // Qdrant vector database
    // In-memory mock vector DB.
    let vector_db: Arc<dyn VectorDB> = Arc::new(MockVectorDB::new());

    // LLM via cassette (replay/record/real) — see create_llm_from_env above.
    // `None` (no replay, no credentials) propagates out of this builder, which
    // both callers already treat as "skip", so it needs no separate guard.
    let llm: Arc<dyn Llm> = create_llm_from_env("hard_mode_orphan_sweep")?;

    Some((
        storage,
        database,
        graph_db,
        vector_db,
        embedding_engine,
        llm,
    ))
}

const DOC1_TEXT: &str = "Alice is a researcher at TechCorp. Alice studies machine learning.";
const DOC2_TEXT: &str = "Bob is an engineer at TechCorp. Bob develops cloud infrastructure.";

#[tokio::test]
async fn test_hard_mode_sweeps_orphan_entities() {
    // ── Infrastructure setup ────────────────────────────────────────────────
    let temp_dir = TempDir::new().expect("temp dir");
    let Some((storage, database, graph_db, vector_db, embedding_engine, llm)) =
        setup_infrastructure(&temp_dir).await
    else {
        eprintln!(
            "SKIPPED test_hard_mode_sweeps_orphan_entities: no LLM \
             (set COGNEE_TEST_REPLAY=1 for the cassette, or OPENAI_* for a live run)"
        );
        return;
    };

    let owner_id = Uuid::nil();

    // ── Ingest two documents into the same dataset ──────────────────────────
    let ingest = AddPipeline::new(Arc::clone(&storage), database.clone() as Arc<dyn IngestDb>)
        .with_thread_pool(Arc::new(
            cognee_core::RayonThreadPool::with_default_threads().unwrap(),
        ))
        .with_graph_db(Arc::clone(&graph_db))
        .with_vector_db(Arc::clone(&vector_db))
        .with_database(database.clone());

    let data_items_1 = ingest
        .add(
            vec![DataInput::Text(DOC1_TEXT.to_string())],
            "orphan_sweep_ds",
            owner_id,
            None,
        )
        .await
        .expect("ingest doc1");

    let data_items_2 = ingest
        .add(
            vec![DataInput::Text(DOC2_TEXT.to_string())],
            "orphan_sweep_ds",
            owner_id,
            None,
        )
        .await
        .expect("ingest doc2");

    assert_eq!(data_items_1.len(), 1, "Expected 1 data item from doc1");
    assert_eq!(data_items_2.len(), 1, "Expected 1 data item from doc2");

    let doc1_data_id = data_items_1[0].id;
    let doc2_data_id = data_items_2[0].id;

    // ── Cognify both documents together ─────────────────────────────────────
    let config = CognifyConfig::default().with_summarization(false);

    let dataset =
        ops::datasets::get_dataset_by_name_in_tenant(&database, "orphan_sweep_ds", owner_id, None)
            .await
            .expect("get_dataset_by_name_in_tenant")
            .expect("dataset should exist after ingest");

    let mut all_data_items = data_items_1;
    all_data_items.extend(data_items_2);

    let cognify_result = match cognify(
        all_data_items,
        dataset.id,
        None,
        None,
        None,
        llm.clone() as Arc<dyn Llm>,
        storage.clone() as Arc<dyn StorageTrait>,
        graph_db.clone() as Arc<dyn GraphDBTrait>,
        vector_db.clone() as Arc<dyn VectorDB>,
        embedding_engine.clone() as Arc<dyn EmbeddingEngine>,
        database.clone(),
        Arc::new(cognee_database::NoopPipelineRunRepository::new())
            as Arc<dyn cognee_database::PipelineRunRepository>,
        Arc::new(
            cognee_core::RayonThreadPool::with_default_threads().expect("RayonThreadPool init"),
        ) as Arc<dyn cognee_core::CpuPool>,
        Arc::new(NoOpOntologyResolver::new()),
        &config,
    )
    .await
    {
        Ok(r) => r,
        Err(e) => {
            fail_loudly_in_cassette_mode("cognify", &e);
            eprintln!("Skipping test: cognify failed: {e}");
            return;
        }
    };

    assert!(
        !cognify_result.entities.is_empty(),
        "Cognify should extract entities from both documents"
    );
    println!(
        "Cognify: {} chunks, {} entities, {} edges",
        cognify_result.chunks.len(),
        cognify_result.entities.len(),
        cognify_result.edges.len()
    );

    // ── Capture pre-delete graph state ──────────────────────────────────────
    let (pre_delete_nodes, _pre_delete_edges) = graph_db
        .get_graph_data()
        .await
        .expect("get_graph_data before delete");
    let pre_delete_node_count = pre_delete_nodes.len();

    assert!(
        pre_delete_node_count > 0,
        "Graph should have nodes after cognify"
    );
    println!("Pre-delete graph: {pre_delete_node_count} nodes");

    // ── Plant degree-one entities the sweep must tell apart (SDK-1694 O9) ───
    // Each has one `is_a` edge to a type of its own, so both it and its type
    // are degree-one whatever the LLM extracted. `claimed` (and its type) has
    // a ledger row of doc2's, as an ontology class doc2 reached would;
    // `stray` (and its type) has no row at all.
    let claimed = plant_degree_one_entity(&graph_db, "ClaimedClass").await;
    let stray = plant_degree_one_entity(&graph_db, "StrayClass").await;
    ops::graph_storage::upsert_nodes(
        &database,
        &[(claimed.0, "Entity"), (claimed.1, "EntityType")].map(|(slug, node_type)| {
            cognee_database::GraphNode {
                id: Uuid::new_v4(),
                slug,
                user_id: owner_id,
                data_id: doc2_data_id,
                dataset_id: dataset.id,
                pipeline_run_id: None,
                label: None,
                node_type: node_type.into(),
                indexed_fields: serde_json::json!(["name"]),
                attributes: None,
                created_at: chrono::Utc::now(),
            }
        }),
    )
    .await
    .expect("claim the planted entity for doc2");

    // ── Delete doc1 with Hard mode ──────────────────────────────────────────
    let delete_svc =
        DeleteService::new(Arc::clone(&storage), database.clone() as Arc<dyn DeleteDb>)
            .with_graph_db(Arc::clone(&graph_db))
            .with_vector_db(Arc::clone(&vector_db));

    let result = delete_svc
        .execute(&DeleteRequest {
            scope: DeleteScope::Data {
                owner_id,
                data_id: doc1_data_id,
                dataset_name: Some("orphan_sweep_ds".to_string()),
                delete_dataset_if_empty: false,
                tenant_id: None,
            },
            mode: DeleteMode::Hard,
            memory_only: false,
        })
        .await
        .expect("hard delete should succeed");

    println!(
        "Delete result: deleted_data={}, deleted_orphan_entities={}, \
         deleted_orphan_entity_types={}, deleted_orphan_edge_types={}",
        result.deleted_data,
        result.deleted_orphan_entities,
        result.deleted_orphan_entity_types,
        result.deleted_orphan_edge_types,
    );

    // ── Verify the sweep keeps claimed nodes and removes unclaimed ones ─────
    // Since SDK-1694 O9 the degree-one sweep keeps an entity or a type any
    // ledger row still names (doc2's planted class survives the delete of
    // doc1), and still removes one no row names.
    for (id, what) in [(claimed.0, "entity"), (claimed.1, "type")] {
        assert!(
            graph_db.has_node(&id.to_string()).await.expect("has_node"),
            "the hard sweep removed doc2's degree-one {what}"
        );
    }
    for (id, what) in [(stray.0, "entity"), (stray.1, "type")] {
        assert!(
            !graph_db.has_node(&id.to_string()).await.expect("has_node"),
            "the hard sweep kept an unclaimed degree-one {what}"
        );
    }
    assert!(
        result.deleted_orphan_entities >= 1 && result.deleted_orphan_entity_types >= 1,
        "the stray entity and its type are counted: entities={}, types={}",
        result.deleted_orphan_entities,
        result.deleted_orphan_entity_types,
    );

    // ── Verify graph node count decreased ───────────────────────────────────
    let (post_delete_nodes, _post_delete_edges) = graph_db
        .get_graph_data()
        .await
        .expect("get_graph_data after delete");
    let post_delete_node_count = post_delete_nodes.len();

    println!("Post-delete graph: {post_delete_node_count} nodes (was {pre_delete_node_count})");

    assert!(
        post_delete_node_count < pre_delete_node_count,
        "Graph node count should decrease after hard delete; \
         before={pre_delete_node_count}, after={post_delete_node_count}",
    );

    // ── Verify graph is NOT empty (doc2 nodes survive) ──────────────────────
    assert!(
        post_delete_node_count > 0,
        "Graph should NOT be empty — doc2 nodes must survive"
    );

    // ── Verify at least one data item was deleted ───────────────────────────
    assert!(
        result.deleted_data >= 1,
        "At least one data item should be deleted; got {}",
        result.deleted_data,
    );

    println!("test_hard_mode_sweeps_orphan_entities PASSED");
}

#[tokio::test]
async fn test_soft_mode_preserves_orphan_entities() {
    // ── Infrastructure setup ────────────────────────────────────────────────
    let temp_dir = TempDir::new().expect("temp dir");
    let Some((storage, database, graph_db, vector_db, embedding_engine, llm)) =
        setup_infrastructure(&temp_dir).await
    else {
        return;
    };

    let owner_id = Uuid::nil();

    // ── Ingest two documents into the same dataset ──────────────────────────
    let ingest = AddPipeline::new(Arc::clone(&storage), database.clone() as Arc<dyn IngestDb>)
        .with_thread_pool(Arc::new(
            cognee_core::RayonThreadPool::with_default_threads().unwrap(),
        ))
        .with_graph_db(Arc::clone(&graph_db))
        .with_vector_db(Arc::clone(&vector_db))
        .with_database(database.clone());

    let data_items_1 = ingest
        .add(
            vec![DataInput::Text(DOC1_TEXT.to_string())],
            "soft_sweep_ds",
            owner_id,
            None,
        )
        .await
        .expect("ingest doc1");

    let data_items_2 = ingest
        .add(
            vec![DataInput::Text(DOC2_TEXT.to_string())],
            "soft_sweep_ds",
            owner_id,
            None,
        )
        .await
        .expect("ingest doc2");

    let doc1_data_id = data_items_1[0].id;

    // ── Cognify both documents together ─────────────────────────────────────
    let config = CognifyConfig::default().with_summarization(false);

    let dataset =
        ops::datasets::get_dataset_by_name_in_tenant(&database, "soft_sweep_ds", owner_id, None)
            .await
            .expect("get_dataset_by_name_in_tenant")
            .expect("dataset should exist after ingest");

    let mut all_data_items = data_items_1;
    all_data_items.extend(data_items_2);

    if let Err(e) = cognify(
        all_data_items,
        dataset.id,
        None,
        None,
        None,
        llm.clone() as Arc<dyn Llm>,
        storage.clone() as Arc<dyn StorageTrait>,
        graph_db.clone() as Arc<dyn GraphDBTrait>,
        vector_db.clone() as Arc<dyn VectorDB>,
        embedding_engine.clone() as Arc<dyn EmbeddingEngine>,
        database.clone(),
        Arc::new(cognee_database::NoopPipelineRunRepository::new())
            as Arc<dyn cognee_database::PipelineRunRepository>,
        Arc::new(
            cognee_core::RayonThreadPool::with_default_threads().expect("RayonThreadPool init"),
        ) as Arc<dyn cognee_core::CpuPool>,
        Arc::new(NoOpOntologyResolver::new()),
        &config,
    )
    .await
    {
        fail_loudly_in_cassette_mode("cognify (re-add)", &e);
        eprintln!("Skipping test: cognify failed: {e}");
        return;
    }

    // ── Capture pre-delete graph state ──────────────────────────────────────
    let (pre_delete_nodes, _) = graph_db
        .get_graph_data()
        .await
        .expect("get_graph_data before delete");
    let pre_delete_node_count = pre_delete_nodes.len();

    // ── Delete doc1 with Soft mode ──────────────────────────────────────────
    let delete_svc =
        DeleteService::new(Arc::clone(&storage), database.clone() as Arc<dyn DeleteDb>)
            .with_graph_db(Arc::clone(&graph_db))
            .with_vector_db(Arc::clone(&vector_db));

    let result = delete_svc
        .execute(&DeleteRequest {
            scope: DeleteScope::Data {
                owner_id,
                data_id: doc1_data_id,
                dataset_name: Some("soft_sweep_ds".to_string()),
                delete_dataset_if_empty: false,
                tenant_id: None,
            },
            mode: DeleteMode::Soft,
            memory_only: false,
        })
        .await
        .expect("soft delete should succeed");

    // ── Verify soft mode does NOT sweep orphans ─────────────────────────────
    assert_eq!(
        result.deleted_orphan_entities, 0,
        "Soft mode should NOT sweep orphan entities"
    );
    assert_eq!(
        result.deleted_orphan_entity_types, 0,
        "Soft mode should NOT sweep orphan entity types"
    );
    assert_eq!(
        result.deleted_orphan_edge_types, 0,
        "Soft mode does not run the orphan sweep, so it frees no EdgeType point there"
    );

    // ── Verify data was still deleted ───────────────────────────────────────
    assert!(
        result.deleted_data >= 1,
        "At least one data item should be deleted even in soft mode; got {}",
        result.deleted_data,
    );

    // Graph may or may not have fewer nodes (provenance nodes removed in both
    // modes), but orphan sweep specifically should not fire.
    let (post_delete_nodes, _) = graph_db
        .get_graph_data()
        .await
        .expect("get_graph_data after delete");
    let post_delete_node_count = post_delete_nodes.len();

    // The graph should still have nodes — at minimum the doc2 nodes.
    assert!(
        post_delete_node_count > 0,
        "Graph should NOT be empty after soft delete — doc2 nodes must survive"
    );

    println!(
        "Soft delete: graph went from {pre_delete_node_count} to {post_delete_node_count} nodes (orphan sweep skipped)"
    );

    println!("test_soft_mode_preserves_orphan_entities PASSED");
}

/// Add an `Entity` named `name` and an `EntityType` of its own, joined by one
/// `is_a` edge, so both are degree-one. Returns their ids.
async fn plant_degree_one_entity(graph_db: &Arc<dyn GraphDBTrait>, name: &str) -> (Uuid, Uuid) {
    let (entity, entity_type) = (Uuid::new_v4(), Uuid::new_v4());
    graph_db
        .add_node_raw(serde_json::json!({"id": entity.to_string(), "type": "Entity", "name": name}))
        .await
        .expect("add the planted entity");
    graph_db
        .add_node_raw(serde_json::json!({
            "id": entity_type.to_string(),
            "type": "EntityType",
            "name": format!("{name} type"),
        }))
        .await
        .expect("add the planted type");
    graph_db
        .add_edge(&entity.to_string(), &entity_type.to_string(), "is_a", None)
        .await
        .expect("add the planted is_a edge");
    (entity, entity_type)
}
