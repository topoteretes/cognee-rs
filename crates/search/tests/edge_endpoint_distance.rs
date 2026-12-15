#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code — panics are acceptable failures"
)]
//! `brute_force_triplet_search` ranks an edge from its endpoints, not from a
//! vector of its own.
//!
//! Python stopped embedding edge texts (SDK-1613): cognify no longer writes an
//! `EdgeType_relationship_name` collection and search no longer reads one. An
//! edge's distance is the mean of its endpoints' vector distances (a chunk's
//! `contains` edge takes the chunk's), brought closer by up to half when its
//! own text carries the query's words (`edge_distance.py`). A store that still
//! holds an `EdgeType` collection from an older run is not read.
//!
//! Run with:
//!   cargo test --package cognee-search --test it edge_endpoint_distance:: -- --nocapture

use async_trait::async_trait;
use cognee_embedding::{EmbeddingEngine, EmbeddingResult};
use cognee_graph::{GraphDBTrait, MockGraphDB};
use cognee_models::EdgeType;
use cognee_search::graph_retrieval::{
    GraphRetrievalConfig, RankedGraphEdge, brute_force_triplet_search,
};
use cognee_vector::{MockVectorDB, VectorDB, VectorPoint};
use serde_json::{Value, json};
use std::borrow::Cow;
use std::collections::HashMap;
use uuid::Uuid;

/// Every text embeds to the same 2-D unit vector, so a stored point's own vector
/// alone decides its cosine similarity to the query and every distance in these
/// tests is exact and model-free.
struct AlignedEmbedding;

#[async_trait]
impl EmbeddingEngine for AlignedEmbedding {
    async fn embed(&self, texts: &[&str]) -> EmbeddingResult<Vec<Vec<f32>>> {
        Ok(texts.iter().map(|_| vec![1.0, 0.0]).collect())
    }
    fn dimension(&self) -> usize {
        2
    }
    fn batch_size(&self) -> usize {
        8
    }
    fn max_sequence_length(&self) -> usize {
        128
    }
}

/// Every element distance is scaled by `2 - importance_weight` before it is
/// summed; none of these nodes carries a weight, so it is Python's default 0.5.
const SCALE: f32 = 1.5;

/// A vector at cosine distance `distance` from the query vector `[1, 0]`.
fn at_distance(distance: f32) -> Vec<f32> {
    let similarity = 1.0 - distance;
    vec![similarity, (1.0 - similarity * similarity).max(0.0).sqrt()]
}

fn props(pairs: &[(&'static str, Value)]) -> HashMap<Cow<'static, str>, Value> {
    pairs
        .iter()
        .map(|(k, v)| (Cow::Borrowed(*k), v.clone()))
        .collect()
}

/// Index each node in `(data_type, field)` at its distance from the query and
/// add it to the graph with its type.
async fn seed_nodes(
    vector_db: &MockVectorDB,
    graph: &MockGraphDB,
    nodes: &[(Uuid, &str, &str, &str, f32)],
) {
    for &(id, name, data_type, field, distance) in nodes {
        if !vector_db.has_collection(data_type, field).await.unwrap() {
            vector_db
                .create_collection(data_type, field, 2)
                .await
                .unwrap();
        }
        vector_db
            .index_points(
                data_type,
                field,
                &[VectorPoint::new(id, at_distance(distance))
                    .with_metadata("id", json!(id.to_string()))],
            )
            .await
            .unwrap();
        graph
            .add_node_raw(json!({ "id": id.to_string(), "name": name, "type": data_type }))
            .await
            .unwrap();
    }
}

fn config() -> GraphRetrievalConfig {
    GraphRetrievalConfig {
        top_k: 100,
        ..Default::default()
    }
}

fn score_of(ranked: &[RankedGraphEdge], relationship_name: &str) -> f32 {
    ranked
        .iter()
        .find(|edge| edge.relationship_name == relationship_name)
        .unwrap_or_else(|| panic!("no ranked edge named {relationship_name:?}: {ranked:?}"))
        .score
}

/// An edge between two entities takes the mean of their distances.
#[tokio::test]
async fn an_edge_takes_the_mean_of_its_endpoints_distances() {
    let alice = Uuid::from_u128(0x01);
    let acme = Uuid::from_u128(0x02);
    let vector_db = MockVectorDB::new();
    let graph = MockGraphDB::new();
    seed_nodes(
        &vector_db,
        &graph,
        &[
            (alice, "Alice", "Entity", "name", 0.0),
            (acme, "Acme", "Entity", "name", 0.4),
        ],
    )
    .await;
    graph
        .add_edge(
            &alice.to_string(),
            &acme.to_string(),
            "works_at",
            Some(props(&[("edge_text", json!("Alice is employed by Acme"))])),
        )
        .await
        .unwrap();

    let ranked = brute_force_triplet_search(
        "where does she go",
        &vector_db,
        &AlignedEmbedding,
        &graph,
        &config(),
    )
    .await
    .unwrap();
    // 0.0 (Alice) + 0.4 (Acme) + 0.2 (the edge: their mean), each scaled.
    let score = score_of(&ranked, "works_at");
    assert!((score - SCALE * 0.6).abs() < 1e-5, "got {score}");
}

/// A chunk's `contains` edge says what the chunk says about the entity: it
/// takes the chunk's distance, not the mean.
#[tokio::test]
async fn a_chunk_contains_edge_takes_the_chunk_distance() {
    let chunk = Uuid::from_u128(0x11);
    let alice = Uuid::from_u128(0x12);
    let vector_db = MockVectorDB::new();
    let graph = MockGraphDB::new();
    seed_nodes(
        &vector_db,
        &graph,
        &[
            (chunk, "chunk", "DocumentChunk", "text", 0.2),
            (alice, "Alice", "Entity", "name", 0.8),
        ],
    )
    .await;
    graph
        .add_edge(&chunk.to_string(), &alice.to_string(), "contains", None)
        .await
        .unwrap();

    let ranked = brute_force_triplet_search("q", &vector_db, &AlignedEmbedding, &graph, &config())
        .await
        .unwrap();
    // 0.2 (chunk) + 0.8 (Alice) + 0.2 (the edge: the chunk's), each scaled.
    let score = score_of(&ranked, "contains");
    assert!((score - SCALE * 1.2).abs() < 1e-5, "got {score}");
}

/// The relation's own words count: of two edges equally near by their
/// endpoints, the one whose text carries the query's words ranks first, by up
/// to half its distance. The text is the nonblank `edge_text`, else the
/// relationship name (`EdgeType::retrieval_text`).
#[tokio::test]
async fn a_relation_carrying_the_query_s_words_comes_closer() {
    let alice = Uuid::from_u128(0x21);
    let oslo = Uuid::from_u128(0x22);
    let acme = Uuid::from_u128(0x23);
    let vector_db = MockVectorDB::new();
    let graph = MockGraphDB::new();
    seed_nodes(
        &vector_db,
        &graph,
        &[
            (alice, "Alice", "Entity", "name", 0.4),
            (oslo, "Oslo", "Entity", "name", 0.4),
            (acme, "Acme", "Entity", "name", 0.4),
        ],
    )
    .await;
    // A blank edge_text: the relationship name is the text.
    graph
        .add_edge(
            &alice.to_string(),
            &oslo.to_string(),
            "has_office_in",
            Some(props(&[("edge_text", json!("   "))])),
        )
        .await
        .unwrap();
    graph
        .add_edge(&alice.to_string(), &acme.to_string(), "works_at", None)
        .await
        .unwrap();

    let ranked = brute_force_triplet_search(
        "Who has an office?",
        &vector_db,
        &AlignedEmbedding,
        &graph,
        &config(),
    )
    .await
    .unwrap();
    assert_eq!(ranked[0].relationship_name, "has_office_in");
    // "office" is the query's one word, and only this relation carries it.
    let matched = score_of(&ranked, "has_office_in");
    assert!(
        (matched - SCALE * (0.8 + 0.2)).abs() < 1e-5,
        "got {matched}"
    );
    let unmatched = score_of(&ranked, "works_at");
    assert!(
        (unmatched - SCALE * (0.8 + 0.4)).abs() < 1e-5,
        "got {unmatched}"
    );
}

/// A store that still holds an `EdgeType_relationship_name` collection (an
/// older cognify wrote one) is not read: an `EdgeType` row that would have put
/// the edge at distance 0 changes nothing.
#[tokio::test]
async fn a_legacy_edge_type_collection_is_not_read() {
    let alice = Uuid::from_u128(0x31);
    let bob = Uuid::from_u128(0x32);
    let vector_db = MockVectorDB::new();
    let graph = MockGraphDB::new();
    seed_nodes(
        &vector_db,
        &graph,
        &[
            (alice, "Alice", "Entity", "name", 0.2),
            (bob, "Bob", "Entity", "name", 0.6),
        ],
    )
    .await;
    graph
        .add_edge(&alice.to_string(), &bob.to_string(), "knows", None)
        .await
        .unwrap();

    let search = || async {
        brute_force_triplet_search("q", &vector_db, &AlignedEmbedding, &graph, &config())
            .await
            .unwrap()
    };
    let without = search().await;

    vector_db
        .create_collection("EdgeType", "relationship_name", 2)
        .await
        .unwrap();
    let id = EdgeType::deterministic_id("knows");
    vector_db
        .index_points(
            "EdgeType",
            "relationship_name",
            &[VectorPoint::new(id, vec![1.0, 0.0])
                .with_metadata("id", json!(id.to_string()))
                .with_metadata("text", json!("knows"))],
        )
        .await
        .unwrap();
    let with = search().await;

    // 0.2 + 0.6 + 0.4 (the mean), each scaled; the row's 0 is not taken.
    let score = score_of(&with, "knows");
    assert!((score - SCALE * 1.2).abs() < 1e-5, "got {score}");
    assert!((score - score_of(&without, "knows")).abs() < 1e-6);
}

/// An edge whose endpoints have no vector match keeps the penalty. Here the
/// far end is not a hit and the near end only reaches the ranking as a seed.
#[tokio::test]
async fn an_edge_no_endpoint_scores_keeps_the_penalty() {
    let alice = Uuid::from_u128(0x41);
    let far = Uuid::from_u128(0x42);
    let other = Uuid::from_u128(0x43);
    let vector_db = MockVectorDB::new();
    let graph = MockGraphDB::new();
    seed_nodes(
        &vector_db,
        &graph,
        &[(alice, "Alice", "Entity", "name", 0.0)],
    )
    .await;
    for (id, name) in [(far, "Far"), (other, "Other")] {
        graph
            .add_node_raw(json!({ "id": id.to_string(), "name": name, "type": "Entity" }))
            .await
            .unwrap();
    }
    graph
        .add_edge(&alice.to_string(), &far.to_string(), "near_edge", None)
        .await
        .unwrap();
    graph
        .add_edge(&far.to_string(), &other.to_string(), "far_edge", None)
        .await
        .unwrap();

    let projection = GraphRetrievalConfig {
        neighborhood_depth: Some(2),
        ..config()
    };
    let ranked =
        brute_force_triplet_search("q", &vector_db, &AlignedEmbedding, &graph, &projection)
            .await
            .unwrap();
    // near_edge: Alice's 0 is its distance; far_edge: none, so the penalty.
    let near = score_of(&ranked, "near_edge");
    assert!((near - SCALE * 6.5).abs() < 1e-5, "got {near}");
    let far_score = score_of(&ranked, "far_edge");
    assert!(
        (far_score - SCALE * 3.0 * 6.5).abs() < 1e-5,
        "got {far_score}"
    );
}
