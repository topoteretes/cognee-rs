#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code — panics are acceptable failures"
)]
//! `ONTOLOGY_MODE=strict` end to end (SDK-1064 O5): add -> cognify with a
//! scripted LLM, then read what reached the graph store.
//!
//! Python's strict mode (`_canonicalize_extracted_graph(strict=True)`) keeps
//! an extracted entity only when the ontology grounds its type or its name,
//! drops the rest with their edges, and refuses a run over an ontology that
//! loaded nothing.

use std::sync::Arc;

use cognee_cognify::{CognifyConfig, CognifyError, OntologyMode, cognify};
use cognee_database::{DatabaseConnection, IngestDb, connect, initialize, ops};
use cognee_embedding::{EmbeddingEngine, MockEmbeddingEngine};
use cognee_graph::{GraphDBTrait, LadybugAdapter};
use cognee_ingestion::AddPipeline;
use cognee_llm::Llm;
use cognee_models::{Data, DataInput};
use cognee_ontology::{OntologyFileInput, OntologyResolver, RdfLibOntologyResolver};
use cognee_storage::{LocalStorage, StorageTrait};
use cognee_test_utils::{MockLlm, MockVectorDB};
use cognee_vector::VectorDB;
use serde_json::json;
use tempfile::TempDir;
use uuid::Uuid;

const ONTOLOGY_FIXTURE: &str = "tests/test_data/ontology/tech_taxonomy.ttl";
const TEXT: &str = "TechCorp uses DeepSort. A ghost haunts the office.";

struct Stores {
    _dir: TempDir,
    storage: Arc<dyn StorageTrait>,
    database: Arc<DatabaseConnection>,
    graph_db: Arc<dyn GraphDBTrait>,
    vector_db: Arc<dyn VectorDB>,
    embedding_engine: Arc<dyn EmbeddingEngine>,
    dataset_id: Uuid,
    data_items: Vec<Data>,
}

async fn stores(dataset: &str) -> Stores {
    let dir = TempDir::new().expect("temp dir");
    let storage: Arc<dyn StorageTrait> = Arc::new(LocalStorage::new(dir.path().join("storage")));
    storage.initialize().await.expect("storage.initialize");

    let db_path = dir.path().join("cognee.db");
    std::fs::File::create(&db_path).expect("create sqlite db file");
    let db = connect(&format!("sqlite://{}", db_path.display()))
        .await
        .expect("connect");
    initialize(&db).await.expect("initialize");
    let database = Arc::new(db);

    let graph_path = dir.path().join("graph").to_string_lossy().to_string();
    let graph_db: Arc<dyn GraphDBTrait> = Arc::new(
        LadybugAdapter::new(&graph_path)
            .await
            .expect("LadybugAdapter::new"),
    );
    graph_db.initialize().await.expect("graph_db.initialize");
    let vector_db: Arc<dyn VectorDB> = Arc::new(MockVectorDB::new());

    let owner_id = Uuid::nil();
    let data_items = AddPipeline::new(Arc::clone(&storage), database.clone() as Arc<dyn IngestDb>)
        .with_thread_pool(Arc::new(
            cognee_core::RayonThreadPool::with_default_threads().expect("thread pool"),
        ))
        .with_graph_db(Arc::clone(&graph_db))
        .with_vector_db(Arc::clone(&vector_db))
        .with_database(database.clone())
        .add(
            vec![DataInput::Text(TEXT.to_string())],
            dataset,
            owner_id,
            None,
        )
        .await
        .expect("ingest.add");
    let dataset_id =
        ops::datasets::get_dataset_by_name_in_tenant(&database, dataset, owner_id, None)
            .await
            .expect("dataset lookup")
            .expect("dataset exists after add")
            .id;

    Stores {
        _dir: dir,
        storage,
        database,
        graph_db,
        vector_db,
        embedding_engine: Arc::new(MockEmbeddingEngine::new(8)),
        dataset_id,
        data_items,
    }
}

/// TechCorp (an `Organisation`) and DeepSort (an `Algorithm`) are grounded by
/// their types; Ghost (`Phantom`) is grounded by nothing.
fn scripted_llm() -> Arc<dyn Llm> {
    Arc::new(MockLlm::new(vec![
        json!({
            "nodes": [
                {"id": "techcorp", "name": "TechCorp", "type": "Organisation", "description": "A company"},
                {"id": "deepsort", "name": "DeepSort", "type": "Algorithm", "description": "A ranking algorithm"},
                {"id": "ghost", "name": "Ghost", "type": "Phantom", "description": "Haunts the office"}
            ],
            "edges": [
                {"source_node_id": "techcorp", "target_node_id": "deepsort", "relationship_name": "uses"},
                {"source_node_id": "ghost", "target_node_id": "techcorp", "relationship_name": "haunts"}
            ]
        })
        .to_string(),
    ]))
}

async fn run(
    stores: &Stores,
    ontology: Arc<dyn OntologyResolver>,
    mode: OntologyMode,
) -> Result<(), CognifyError> {
    cognify(
        stores.data_items.clone(),
        stores.dataset_id,
        Some(Uuid::nil()),
        None,
        None,
        scripted_llm(),
        stores.storage.clone(),
        stores.graph_db.clone(),
        stores.vector_db.clone(),
        stores.embedding_engine.clone(),
        stores.database.clone(),
        Arc::new(cognee_database::NoopPipelineRunRepository::new())
            as Arc<dyn cognee_database::PipelineRunRepository>,
        Arc::new(cognee_core::RayonThreadPool::with_default_threads().expect("pool"))
            as Arc<dyn cognee_core::CpuPool>,
        ontology,
        &CognifyConfig::default()
            .with_summarization(false)
            .with_ontology_mode(mode),
    )
    .await
    .map(|_| ())
}

fn tech_ontology() -> Arc<dyn OntologyResolver> {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(ONTOLOGY_FIXTURE);
    Arc::new(RdfLibOntologyResolver::new(OntologyFileInput::Path(path)).expect("fixture loads"))
}

async fn graph_names_and_edges(graph_db: &Arc<dyn GraphDBTrait>) -> (Vec<String>, Vec<String>) {
    let (nodes, edges) = graph_db.get_graph_data().await.expect("graph data");
    let names = nodes
        .iter()
        .filter_map(|(_, props)| props.get("name").and_then(|v| v.as_str()))
        .map(str::to_string)
        .collect();
    let relationships = edges.iter().map(|(_, _, rel, _)| rel.clone()).collect();
    (names, relationships)
}

#[tokio::test]
async fn strict_mode_keeps_only_grounded_entities_in_the_graph() {
    let stores = stores("strict_mode_dataset").await;
    run(&stores, tech_ontology(), OntologyMode::Strict)
        .await
        .expect("strict cognify over a loaded ontology");

    let (names, relationships) = graph_names_and_edges(&stores.graph_db).await;
    assert!(names.iter().any(|n| n == "techcorp"), "{names:?}");
    assert!(names.iter().any(|n| n == "deepsort"), "{names:?}");
    assert!(!names.iter().any(|n| n == "ghost"), "{names:?}");
    assert!(
        relationships.iter().any(|r| r == "uses"),
        "{relationships:?}"
    );
    assert!(
        !relationships.iter().any(|r| r == "haunts"),
        "{relationships:?}"
    );
}

#[tokio::test]
async fn annotate_mode_keeps_ungrounded_entities() {
    let stores = stores("annotate_mode_dataset").await;
    run(&stores, tech_ontology(), OntologyMode::Annotate)
        .await
        .expect("annotate cognify");

    let (names, relationships) = graph_names_and_edges(&stores.graph_db).await;
    assert!(names.iter().any(|n| n == "ghost"), "{names:?}");
    assert!(
        relationships.iter().any(|r| r == "haunts"),
        "{relationships:?}"
    );
}

#[tokio::test]
async fn strict_mode_refuses_an_empty_ontology_before_any_work() {
    let stores = stores("strict_empty_dataset").await;
    let empty: Arc<dyn OntologyResolver> = Arc::new(
        RdfLibOntologyResolver::new(OntologyFileInput::from("no-such-ontology.owl"))
            .expect("a missing file is skipped"),
    );
    let error = run(&stores, empty, OntologyMode::Strict)
        .await
        .expect_err("strict over an empty ontology is refused");
    assert!(
        matches!(error, CognifyError::EmptyOntologyInStrictMode(_)),
        "{error:?}"
    );
    let (names, _) = graph_names_and_edges(&stores.graph_db).await;
    assert!(names.is_empty(), "nothing was written: {names:?}");
}
