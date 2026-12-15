#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code — panics are acceptable failures"
)]
//! What `improve()` learned survives a later cognify that writes the same
//! nodes and edges again (Python `test_feedback_weights_memify_pipeline.py`,
//! commit `07c010856` "Keep learned feedback weights across graph upserts").
//!
//! A second document that mentions entities already in the graph makes
//! cognify write their `Entity` and `EntityType` nodes and their `is_a` edges
//! again — `is_a` is a structural edge, re-sent every run — each carrying
//! only the default `feedback_weight` of 0.5. The Ladybug upserts replace the
//! whole property blob, so without carrying the stored learned properties
//! into it every re-ingest reset the weights and the truth state.
//!
//! Offline: a scripted extraction LLM (`token_graph_llm`) and a real Ladybug
//! graph.

use crate::rollback_harness;
use crate::token_graph_llm;

use std::collections::HashMap;
use std::sync::Arc;

use cognee_cognify::cognify;
use cognee_database::{DatabaseConnection, connect, initialize};
use cognee_embedding::mock::MockEmbeddingEngine;
use cognee_graph::{GraphDBTrait, LadybugAdapter, NodeTruthState};
use cognee_llm::Llm;
use cognee_models::{Data, Entity, EntityType};
use cognee_ontology::NoOpOntologyResolver;
use cognee_storage::{MockStorage, StorageTrait};
use cognee_utils::id_generation::generate_edge_object_id;
use cognee_vector::MockVectorDB;
use rollback_harness::extraction_config;
use tempfile::TempDir;
use token_graph_llm::TypesLlm;
use uuid::Uuid;

struct Run {
    _dir: TempDir,
    graph: Arc<dyn GraphDBTrait>,
    db: Arc<DatabaseConnection>,
    storage: Arc<MockStorage>,
    vector: Arc<MockVectorDB>,
    dataset_id: Uuid,
    owner_id: Uuid,
}

impl Run {
    async fn new() -> Self {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("graph").to_string_lossy().to_string();
        let graph: Arc<dyn GraphDBTrait> = Arc::new(LadybugAdapter::new(&path).await.unwrap());
        graph.initialize().await.unwrap();
        let dataset_id = Uuid::new_v4();
        let owner_id = Uuid::new_v4();
        let conn = connect("sqlite::memory:").await.unwrap();
        initialize(&conn).await.unwrap();
        cognee_database::ops::datasets::create_dataset(
            &conn,
            cognee_models::Dataset::new("learned".into(), owner_id, None, dataset_id),
        )
        .await
        .unwrap();
        Self {
            _dir: dir,
            graph,
            db: Arc::new(conn),
            storage: Arc::new(MockStorage::new()),
            vector: Arc::new(MockVectorDB::new()),
            dataset_id,
            owner_id,
        }
    }

    async fn cognify(&self, name: &str, text: &str) {
        let id = Uuid::new_v4();
        let location = self
            .storage
            .store(text.as_bytes(), &format!("{name}-{id}.txt"))
            .await
            .unwrap();
        let data = Data::builder(
            id,
            name,
            location,
            name,
            "txt",
            "text/plain",
            format!("hash-{name}"),
            self.owner_id,
        )
        .build();
        cognify(
            vec![data],
            self.dataset_id,
            Some(self.owner_id),
            None,
            None,
            Arc::new(TypesLlm) as Arc<dyn Llm>,
            Arc::clone(&self.storage) as Arc<dyn StorageTrait>,
            Arc::clone(&self.graph),
            Arc::clone(&self.vector) as Arc<dyn cognee_vector::VectorDB>,
            Arc::new(MockEmbeddingEngine::new(8)),
            Arc::clone(&self.db) as Arc<dyn cognee_database::RelationalDb>,
            Arc::new(cognee_database::NoopPipelineRunRepository::new())
                as Arc<dyn cognee_database::PipelineRunRepository>,
            Arc::new(cognee_core::RayonThreadPool::with_default_threads().unwrap()),
            Arc::new(NoOpOntologyResolver::new()),
            &extraction_config(),
        )
        .await
        .expect("cognify succeeds");
    }
}

#[tokio::test]
async fn a_second_cognify_keeps_learned_node_and_edge_weights() {
    let run = Run::new().await;
    run.cognify("first.txt", "Marie:Person Paris:City Marie~lives_in~Paris")
        .await;

    let marie = Entity::id_for("Marie").to_string();
    let person = EntityType::id_for("person").to_string();
    let is_a = generate_edge_object_id(&marie, &person, "is_a").to_string();
    let lives_in =
        generate_edge_object_id(&marie, &Entity::id_for("Paris").to_string(), "lives_in")
            .to_string();
    let edge_ids = vec![is_a.clone(), lives_in.clone()];
    let node_ids = vec![marie.clone(), person.clone()];
    assert_eq!(
        run.graph
            .get_edge_feedback_weights(&edge_ids)
            .await
            .unwrap(),
        HashMap::from([(is_a.clone(), 0.5), (lives_in.clone(), 0.5)]),
        "the first run stamps both edges with the default"
    );

    // What `improve()` writes: node and edge weights, and the truth state.
    run.graph
        .set_node_feedback_weights(&HashMap::from([
            (marie.clone(), 0.9),
            (person.clone(), 0.2),
        ]))
        .await
        .unwrap();
    run.graph
        .set_edge_feedback_weights(&HashMap::from([
            (is_a.clone(), 0.8),
            (lives_in.clone(), 0.3),
        ]))
        .await
        .unwrap();
    let truth = NodeTruthState {
        truth_alignment: vec![1.0, 0.0],
        truth_epoch: 3,
    };
    run.graph
        .set_node_truth_state(&HashMap::from([(marie.clone(), truth.clone())]))
        .await
        .unwrap();
    let node_weights = run
        .graph
        .get_node_feedback_weights(&node_ids)
        .await
        .unwrap();
    let edge_weights = run
        .graph
        .get_edge_feedback_weights(&edge_ids)
        .await
        .unwrap();
    assert_eq!(node_weights[&marie], 0.9);
    assert_eq!(edge_weights[&is_a], 0.8);

    // A later document re-extracts Marie and Paris: their nodes and the
    // structural `is_a` edges are written again.
    run.cognify(
        "second.txt",
        "Again Marie:Person Paris:City Marie~lives_in~Paris here",
    )
    .await;

    assert_eq!(
        run.graph
            .get_node_feedback_weights(&node_ids)
            .await
            .unwrap(),
        node_weights,
        "re-cognify reset node feedback weights"
    );
    assert_eq!(
        run.graph
            .get_edge_feedback_weights(&edge_ids)
            .await
            .unwrap(),
        edge_weights,
        "re-cognify reset edge feedback weights"
    );
    assert_eq!(
        run.graph
            .get_node_truth_state(std::slice::from_ref(&marie))
            .await
            .unwrap()[&marie],
        truth,
        "re-cognify reset the truth state"
    );
}
