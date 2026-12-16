#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code — panics are acceptable failures"
)]
//! Ranking snapshots for every retriever that orders by a vector score.
//!
//! SDK-1123 flipped `cognee_vector::SearchResult` from a cosine *similarity*
//! (higher is better) to Python's raw *distance* (lower is better). That flip
//! must not move a single result: these tests pin the **order of the returned
//! ids** — never a score value — for each vector-ranked path, proving the flip
//! left every ranking where it was.
//!
//! Every input goes in through the adapters (`index_points`) and every result
//! comes out of a public retriever, so nothing here names the score field.
//! Vectors are 2-D unit vectors at hand-picked angles from the query `[1, 0]`,
//! well apart so no two rows tie, plus the degenerate rows a backend can hold:
//! a zero-norm row, a row exactly opposite the query (similarity -1, distance
//! 2) and a NaN row. A NaN row's position is pinned where a consumer ranks
//! it itself (triplet search, hybrid entity bullets, the hybrid chunk merge)
//! and, for CHUNKS, where only the adapter's sort places it: since SDK-1123
//! that is last, a NaN distance ranking behind every real one.
//!
//! Run with:
//!   cargo test --package cognee-search --test it vector_ranking_snapshots::

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use async_trait::async_trait;
use cognee_embedding::{EmbeddingEngine, EmbeddingResult};
use cognee_graph::{GraphDBTrait, GraphDBTraitExt, MockGraphDB};
use cognee_llm::{GenerationOptions, GenerationResponse, Llm, LlmResult, Message};
use cognee_models::{GlobalContextSummary, Timestamp};
use cognee_search::graph_retrieval::{GraphRetrievalConfig, brute_force_triplet_search};
use cognee_search::retrievers::SearchRetriever;
use cognee_search::types::SearchContext;
use cognee_search::utils::build_global_context_prelude;
use cognee_search::{
    ChunksRetriever, CompletionRetriever, HybridRetriever, PreferenceConfig, SearchParams,
    SummariesRetriever, TemporalHybridRetriever,
};
use cognee_vector::{BruteForceVectorDB, MockVectorDB, VectorDB, VectorPoint};
use serde_json::{Value, json};
use uuid::Uuid;

// ---------------------------------------------------------------------------
// Test doubles
// ---------------------------------------------------------------------------

/// Every query embeds to `[1, 0]`, so a row's rank is set by its own angle.
struct QueryAlongX;

#[async_trait]
impl EmbeddingEngine for QueryAlongX {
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

/// Answers the TEMPORAL window extraction with 18 March 1965 and anything
/// else with `"answer"`. The context paths under test never generate.
struct ScriptedLlm;

#[async_trait]
impl Llm for ScriptedLlm {
    async fn generate(
        &self,
        _messages: Vec<Message>,
        _options: Option<GenerationOptions>,
    ) -> LlmResult<GenerationResponse> {
        Ok(GenerationResponse {
            content: "answer".to_string(),
            model: "scripted".to_string(),
            usage: None,
            finish_reason: Some("stop".to_string()),
        })
    }

    async fn create_structured_output_with_messages_raw(
        &self,
        _messages: Vec<Message>,
        _json_schema: &Value,
        _options: Option<GenerationOptions>,
    ) -> LlmResult<Value> {
        Ok(json!({
            "starts_at": {"year": 1965, "month": 3, "day": 18},
            "ends_at": {"year": 1965, "month": 3, "day": 19},
        }))
    }

    fn model(&self) -> std::borrow::Cow<'_, str> {
        std::borrow::Cow::from("scripted")
    }
}

// ---------------------------------------------------------------------------
// Vectors and rows
// ---------------------------------------------------------------------------

/// The unit vector `degrees` away from the query `[1, 0]`: cosine similarity
/// `cos(degrees)`, cosine distance `1 - cos(degrees)`.
fn at(degrees: f64) -> Vec<f32> {
    let radians = degrees.to_radians();
    vec![radians.cos() as f32, radians.sin() as f32]
}

/// A zero-norm row: no direction, so no real similarity to anything.
fn zero_norm() -> Vec<f32> {
    vec![0.0, 0.0]
}

/// A NaN row: every similarity (and distance) computed from it is NaN.
fn nan_vector() -> Vec<f32> {
    vec![f32::NAN, 0.0]
}

/// A deterministic id per readable name.
fn id(name: &str) -> Uuid {
    Uuid::new_v5(&Uuid::NAMESPACE_OID, name.as_bytes())
}

/// A row whose payload carries its `id` and, as `text`, its name.
fn row(name: &str, vector: Vec<f32>) -> VectorPoint {
    VectorPoint::new(id(name), vector)
        .with_metadata("id", json!(id(name).to_string()))
        .with_metadata("text", json!(name))
}

async fn index(db: &dyn VectorDB, data_type: &str, field: &str, points: Vec<VectorPoint>) {
    if !db.has_collection(data_type, field).await.unwrap() {
        db.create_collection(data_type, field, 2).await.unwrap();
    }
    db.index_points(data_type, field, &points).await.unwrap();
}

/// Both in-memory adapters, so each snapshot holds for each of them.
fn in_memory_stores() -> [(&'static str, Arc<dyn VectorDB>); 2] {
    [
        ("brute-force", Arc::new(BruteForceVectorDB::new())),
        ("mock", Arc::new(MockVectorDB::new())),
    ]
}

/// The canonical spread, nearest first: 0°, 30°, 60°, zero-norm (similarity
/// 0, distance 1), 120°, then the exact opposite (similarity -1, distance 2).
/// Indexed out of order so the adapter, not insertion, decides the ranking.
fn spread() -> Vec<VectorPoint> {
    vec![
        row("p120", at(120.0)),
        row("p0", at(0.0)),
        row("opposite", at(180.0)),
        row("p60", at(60.0)),
        row("zero_norm", zero_norm()),
        row("p30", at(30.0)),
    ]
}

const SPREAD_ORDER: [&str; 6] = ["p0", "p30", "p60", "zero_norm", "p120", "opposite"];

/// Each item's payload `text`, in result order.
fn texts(context: &SearchContext) -> Vec<String> {
    context
        .iter()
        .map(|item| item.payload["text"].as_str().unwrap().to_string())
        .collect()
}

/// `kind:label` per hybrid item, in result order: chunks and facts by their
/// text, entities by their name followed by their edge bullets in order.
fn hybrid_snapshot(context: &SearchContext) -> Vec<String> {
    context
        .iter()
        .map(|item| {
            let payload = &item.payload;
            match payload["kind"].as_str().unwrap() {
                "entity" => {
                    let bullets: Vec<&str> = payload["edges"]
                        .as_array()
                        .map(|edges| {
                            edges
                                .iter()
                                .filter_map(|edge| edge["text"].as_str())
                                .collect()
                        })
                        .unwrap_or_default();
                    format!(
                        "entity:{} [{}]",
                        payload["name"].as_str().unwrap(),
                        bullets.join(" | ")
                    )
                }
                kind => format!("{kind}:{}", payload["text"].as_str().unwrap()),
            }
        })
        .collect()
}

// ---------------------------------------------------------------------------
// CHUNKS / SUMMARIES / RAG
// ---------------------------------------------------------------------------

/// CHUNKS ranks nearest first through both the plain search and the
/// node-filtered one (`search_similar_filtered`), on both in-memory adapters:
/// the zero-norm row sits at distance 1, the opposite row last.
#[tokio::test]
async fn chunks_rank_nearest_first() {
    for (adapter, db) in in_memory_stores() {
        let points = spread()
            .into_iter()
            .map(|point| point.with_metadata("belongs_to_set", json!(["s"])))
            .collect();
        index(db.as_ref(), "DocumentChunk", "text", points).await;
        let retriever = ChunksRetriever::new(Arc::clone(&db), Arc::new(QueryAlongX), Some(10));

        let plain = retriever
            .get_context("q", &SearchParams::default())
            .await
            .unwrap();
        assert_eq!(texts(&plain), SPREAD_ORDER, "{adapter}: plain search");

        let filtered = retriever
            .get_context(
                "q",
                &SearchParams {
                    node_name: Some(vec!["s".to_string()]),
                    ..SearchParams::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(texts(&filtered), SPREAD_ORDER, "{adapter}: filtered search");

        let top_three = retriever
            .get_context(
                "q",
                &SearchParams {
                    top_k: Some(3),
                    ..SearchParams::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(texts(&top_three), ["p0", "p30", "p60"], "{adapter}: top_k");
    }
}

/// A NaN row keeps the real rows in their order, and the adapters rank its
/// NaN distance last.
#[tokio::test]
async fn a_nan_row_does_not_reorder_the_real_rows() {
    for (adapter, db) in in_memory_stores() {
        let mut points = spread();
        points.push(row("nan", nan_vector()));
        index(db.as_ref(), "DocumentChunk", "text", points).await;
        let retriever = ChunksRetriever::new(Arc::clone(&db), Arc::new(QueryAlongX), Some(10));

        let context = retriever
            .get_context("q", &SearchParams::default())
            .await
            .unwrap();
        let all = texts(&context);
        assert_eq!(all.len(), 7, "{adapter}: every row comes back: {all:?}");
        assert_eq!(
            all.last().map(String::as_str),
            Some("nan"),
            "{adapter}: NaN last"
        );
        let real: Vec<&str> = all
            .iter()
            .map(String::as_str)
            .filter(|text| *text != "nan")
            .collect();
        assert_eq!(real, SPREAD_ORDER, "{adapter}");
    }
}

/// SUMMARIES ranks `TextSummary_text` nearest first.
#[tokio::test]
async fn summaries_rank_nearest_first() {
    for (adapter, db) in in_memory_stores() {
        index(db.as_ref(), "TextSummary", "text", spread()).await;
        let retriever = SummariesRetriever::new(Arc::clone(&db), Arc::new(QueryAlongX), Some(10));

        let context = retriever
            .get_context("q", &SearchParams::default())
            .await
            .unwrap();
        assert_eq!(texts(&context), SPREAD_ORDER, "{adapter}");
    }
}

fn rag_retriever(db: Arc<dyn VectorDB>) -> CompletionRetriever {
    CompletionRetriever::new(
        db,
        Arc::new(QueryAlongX),
        Arc::new(ScriptedLlm),
        Some(10),
        None,
        None,
        None,
        None,
    )
}

/// RAG_COMPLETION's context is the chunk ranking, nearest first.
#[tokio::test]
async fn rag_context_ranks_nearest_first() {
    for (adapter, db) in in_memory_stores() {
        index(db.as_ref(), "DocumentChunk", "text", spread()).await;
        let context = rag_retriever(db)
            .get_context("q", &SearchParams::default())
            .await
            .unwrap();
        assert_eq!(texts(&context), SPREAD_ORDER, "{adapter}");
    }
}

/// RAG personalization re-sorts in distance space: a liked chunk's distance
/// shrinks by `1 - influence * (2w - 1)` (0.7 here). `liked60` (0.5 → 0.35)
/// passes `p50` (0.357); `liked_opposite` (2.0 → 1.4) passes `p120` (1.5) —
/// a negative similarity scaled up instead would have sunk it further.
#[tokio::test]
async fn rag_personalization_reranks_in_distance_space() {
    let db: Arc<dyn VectorDB> = Arc::new(BruteForceVectorDB::new());
    index(
        db.as_ref(),
        "DocumentChunk",
        "text",
        vec![
            row("p120", at(120.0)),
            row("liked_opposite", at(180.0)),
            row("p0", at(0.0)),
            row("liked60", at(60.0)),
            row("p50", at(50.0)),
        ],
    )
    .await;

    let graph = Arc::new(MockGraphDB::new());
    for name in ["p120", "liked_opposite", "p0", "liked60", "p50"] {
        graph
            .add_node_raw(json!({"id": id(name).to_string(), "type": "DocumentChunk"}))
            .await
            .unwrap();
    }
    let (user, dataset) = (Uuid::new_v4(), Uuid::new_v4());
    let (u, d) = (user.to_string(), dataset.to_string());
    cognee_search::user_preferences::upsert_preference_node(graph.as_ref(), &u, &d, "", 1, "")
        .await
        .unwrap();
    cognee_search::user_preferences::write_prefers_edges(
        graph.as_ref(),
        &u,
        &d,
        &BTreeMap::from([
            (id("liked60").to_string(), 1.0),
            (id("liked_opposite").to_string(), 1.0),
        ]),
        1,
    )
    .await
    .unwrap();

    let retriever = rag_retriever(db).with_graph_db(graph);
    let plain = SearchParams {
        user_id: Some(user),
        dataset_id: Some(dataset),
        ..SearchParams::default()
    };
    assert_eq!(
        texts(&retriever.get_context("q", &plain).await.unwrap()),
        ["p0", "p50", "liked60", "p120", "liked_opposite"]
    );

    let personalized = SearchParams {
        personalization: Some(PreferenceConfig {
            enabled: true,
            influence: 0.3,
            ..PreferenceConfig::default()
        }),
        ..plain
    };
    assert_eq!(
        texts(&retriever.get_context("q", &personalized).await.unwrap()),
        ["p0", "liked60", "p50", "liked_opposite", "p120"]
    );
}

// ---------------------------------------------------------------------------
// HYBRID
// ---------------------------------------------------------------------------

fn edge_text(text: &str) -> Option<HashMap<std::borrow::Cow<'static, str>, Value>> {
    Some(HashMap::from([(
        std::borrow::Cow::Borrowed("edge_text"),
        json!(text),
    )]))
}

/// The hybrid store.
///
/// Chunk lane (`DocumentChunk_text`), similarity to the query:
/// `c_a` 1.0, `c_b` 0.866, `c_c` 0.5, `c_d` 0 (zero-norm), `c_e` -1 (opposite).
///
/// Summary lane (`TextSummary_text`), each pointing at its source chunk:
/// `s_c` → `c_c` at 1.0, `s_e` → `c_e` at 0.985, `s_b` → `c_b` at 0.174.
///
/// The two fusions disagree on this input. RRF (ranks only) puts the chunks
/// both lanes found first: `c_c`, `c_b`, `c_e`, then `c_a`, `c_d`. Relative
/// score fusion (each lane min-max normalised, summary lane × 0.75) gives
/// `c_c` 1.5, `c_a` 1.0, `c_b` 0.933, `c_e` 0.737, `c_d` 0.5.
///
/// Entity lane (`Entity_name`): `alice` 0°, `bob` 15°, then `acme` 50°,
/// `zed` (zero-norm), `oslo` 100°, `rival` 175°. With `entities_top_k = 2`
/// only Alice and Bob are hits; their neighbours are ranked by the distance
/// `score_by_ids` gives them.
///
/// `nancol` is a NaN-vector `DltColumn` neighbour of Alice. Its collection
/// (`DltColumn_properties`) is never searched here (there is no `DltRow`
/// collection), so only `score_by_ids` reaches it: its NaN distance is ranked
/// by the bullet sort alone, after every real distance.
async fn hybrid_store() -> (Arc<dyn VectorDB>, Arc<dyn GraphDBTrait>) {
    let db = MockVectorDB::new();
    index(
        &db,
        "DocumentChunk",
        "text",
        vec![
            row("c_e", at(180.0)),
            row("c_c", at(60.0)),
            row("c_a", at(0.0)),
            row("c_d", zero_norm()),
            row("c_b", at(30.0)),
        ],
    )
    .await;
    let summary = |name: &str, source: &str, degrees: f64| {
        row(name, at(degrees)).with_metadata("source_chunk_id", json!(id(source).to_string()))
    };
    index(
        &db,
        "TextSummary",
        "text",
        vec![
            summary("s_b", "c_b", 80.0),
            summary("s_e", "c_e", 10.0),
            summary("s_c", "c_c", 0.0),
        ],
    )
    .await;
    let entity = |name: &str, vector: Vec<f32>| {
        VectorPoint::new(id(name), vector)
            .with_metadata("id", json!(id(name).to_string()))
            .with_metadata("name", json!(name))
    };
    index(
        &db,
        "Entity",
        "name",
        vec![
            entity("rival", at(175.0)),
            entity("bob", at(15.0)),
            entity("oslo", at(100.0)),
            entity("acme", at(50.0)),
            entity("zed", zero_norm()),
            entity("alice", at(0.0)),
        ],
    )
    .await;
    index(
        &db,
        "DltColumn",
        "properties",
        vec![entity("nancol", nan_vector())],
    )
    .await;

    let graph = MockGraphDB::new();
    for name in ["alice", "bob", "acme", "zed", "oslo", "rival"] {
        graph
            .add_node_raw(json!({"id": id(name).to_string(), "name": name, "type": "Entity"}))
            .await
            .unwrap();
    }
    graph
        .add_node_raw(
            json!({"id": id("nancol").to_string(), "name": "nancol", "type": "DltColumn"}),
        )
        .await
        .unwrap();
    for (source, target, relationship, text) in [
        ("alice", "rival", "opposes", "Alice opposes Rival."),
        ("alice", "oslo", "lives_in", "Alice lives in Oslo."),
        ("alice", "acme", "works_at", "Alice works at Acme."),
        ("alice", "zed", "knows", "Alice knows Zed."),
        ("alice", "nancol", "owns", "Alice owns Nancol."),
        ("bob", "acme", "invests_in", "Bob invests in Acme."),
        ("acme", "oslo", "based_in", "Acme is based in Oslo."),
        ("oslo", "rival", "borders", "Oslo borders Rival."),
        ("acme", "zed", "employs", "Acme employs Zed."),
    ] {
        graph
            .add_edge(
                &id(source).to_string(),
                &id(target).to_string(),
                relationship,
                edge_text(text),
            )
            .await
            .unwrap();
    }
    (Arc::new(db), Arc::new(graph))
}

fn hybrid_retriever(
    db: Arc<dyn VectorDB>,
    graph: Arc<dyn GraphDBTrait>,
    chunks_top_k: usize,
) -> HybridRetriever {
    HybridRetriever::new(
        db,
        Arc::new(QueryAlongX),
        graph,
        Arc::new(ScriptedLlm),
        Some(chunks_top_k),
        Some(2),    // entities_top_k
        Some(3),    // facts_top_k
        Some(5),    // max_edges_per_entity
        None,       // text_summaries_top_k
        Some(true), // use_importance_weight (no chunk carries a weight)
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
    )
}

/// The entity bullets and the facts, shared by both fusion snapshots: Alice's
/// neighbours nearest first (Acme 0.357, Zed 1.0, Oslo 1.17, Rival 1.996,
/// then the NaN `nancol`),
/// Bob's one edge, then the edges between the neighbours — the facts no
/// bullet already shows — by the mean of their endpoints' distances: Acme–Zed
/// 0.68, Acme–Oslo 0.76, Oslo–Rival 1.58.
const HYBRID_ENTITIES_AND_FACTS: [&str; 5] = [
    "entity:alice [Alice works at Acme. | Alice knows Zed. | Alice lives in Oslo. | Alice opposes Rival. | Alice owns Nancol.]",
    "entity:bob [Bob invests in Acme.]",
    "fact:Acme employs Zed.",
    "fact:Acme is based in Oslo.",
    "fact:Oslo borders Rival.",
];

fn with_entities_and_facts(chunks: &[&str]) -> Vec<String> {
    chunks
        .iter()
        .map(|chunk| format!("chunk:{chunk}"))
        .chain(HYBRID_ENTITIES_AND_FACTS.iter().map(|s| (*s).to_string()))
        .collect()
}

#[tokio::test]
async fn hybrid_relative_score_fusion_ranks_by_normalised_similarity() {
    let (db, graph) = hybrid_store().await;
    let context = hybrid_retriever(db, graph, 5)
        .get_context("q", &SearchParams::default())
        .await
        .unwrap();
    assert_eq!(
        hybrid_snapshot(&context),
        with_entities_and_facts(&["c_c", "c_a", "c_b", "c_e", "c_d"])
    );
}

#[tokio::test]
async fn hybrid_reciprocal_rank_fusion_ranks_by_lane_ranks() {
    let (db, graph) = hybrid_store().await;
    let params = SearchParams {
        chunk_lane_fusion: Some("reciprocal_rank".to_string()),
        ..SearchParams::default()
    };
    let context = hybrid_retriever(db, graph, 5)
        .get_context("q", &params)
        .await
        .unwrap();
    assert_eq!(
        hybrid_snapshot(&context),
        with_entities_and_facts(&["c_c", "c_b", "c_e", "c_a", "c_d"])
    );
}

/// The `DocumentChunk_text` + `DltRow_text` merge sorts the two
/// collection-local top-k lists into one, nearest first, and ranks the NaN
/// row it finds after every real one.
#[tokio::test]
async fn hybrid_merges_the_chunk_collections_nearest_first() {
    let db = MockVectorDB::new();
    index(
        &db,
        "DocumentChunk",
        "text",
        vec![
            row("doc0", at(0.0)),
            row("doc_zero_norm", zero_norm()),
            row("doc_opposite", at(180.0)),
        ],
    )
    .await;
    index(
        &db,
        "DltRow",
        "text",
        vec![
            row("row_nan", nan_vector()),
            row("row20", at(20.0)),
            row("row120", at(120.0)),
        ],
    )
    .await;
    // HYBRID refuses an empty graph; one node is enough.
    let graph = MockGraphDB::new();
    graph
        .add_node_raw(json!({"id": id("doc0").to_string(), "type": "DocumentChunk"}))
        .await
        .unwrap();
    let retriever = hybrid_retriever(Arc::new(db), Arc::new(graph), 6);
    let context = retriever
        .get_context(
            "q",
            &SearchParams {
                chunk_lane_fusion: Some("reciprocal_rank".to_string()),
                ..SearchParams::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(
        hybrid_snapshot(&context),
        [
            "chunk:doc0",
            "chunk:row20",
            "chunk:doc_zero_norm",
            "chunk:row120",
            "chunk:doc_opposite",
            "chunk:row_nan",
        ]
    );
}

// ---------------------------------------------------------------------------
// TEMPORAL (temporal hybrid)
// ---------------------------------------------------------------------------

/// The window is 18 March 1965. `t_day_*` contain the day's timestamp,
/// `t_year` only the year's, `t_none_*` no date. The rerank puts the tightest
/// date first and keeps the similarity order among equally tight ones:
/// `t_day_10` (10°) before `t_day_20` (20°) before `t_day_opposite` (180°),
/// then `t_year`, then the undated rows nearest first.
#[tokio::test]
async fn temporal_keeps_similarity_order_among_equally_tight_dates() {
    let db = MockVectorDB::new();
    index(
        &db,
        "DocumentChunk",
        "text",
        vec![
            row("t_day_opposite", at(180.0)),
            row("t_none_zero_norm", zero_norm()),
            row("t_day_20", at(20.0)),
            row("t_year", at(40.0)),
            row("t_none_0", at(0.0)),
            row("t_day_10", at(10.0)),
        ],
    )
    .await;

    let graph = MockGraphDB::new();
    let day = Timestamp::from_text("1965-03-18").unwrap();
    let year = Timestamp::from_text("1965").unwrap();
    graph.add_node(&day).await.unwrap();
    graph.add_node(&year).await.unwrap();
    for name in [
        "t_day_opposite",
        "t_none_zero_norm",
        "t_day_20",
        "t_year",
        "t_none_0",
        "t_day_10",
    ] {
        graph
            .add_node_raw(
                json!({"id": id(name).to_string(), "name": name, "type": "DocumentChunk"}),
            )
            .await
            .unwrap();
    }
    for (chunk, timestamp) in [
        ("t_day_opposite", &day),
        ("t_day_20", &day),
        ("t_day_10", &day),
        ("t_year", &year),
    ] {
        graph
            .add_edge(
                &id(chunk).to_string(),
                &timestamp.base.id.to_string(),
                "contains",
                None,
            )
            .await
            .unwrap();
    }

    let retriever = TemporalHybridRetriever::new(
        Arc::new(db),
        Arc::new(QueryAlongX),
        Arc::new(graph),
        Arc::new(ScriptedLlm),
        Some(6),
        None,
        None,
        None,
        None,
        None,
    );
    let retrieval = retriever
        .retrieve("What happened on 18 March 1965?", &SearchParams::default())
        .await
        .unwrap();
    assert_eq!(retrieval.diagnostics.reason, None, "the rerank ran");
    assert_eq!(
        hybrid_snapshot(&retrieval.context),
        [
            "chunk:t_day_10",
            "chunk:t_day_20",
            "chunk:t_day_opposite",
            "chunk:t_year",
            "chunk:t_none_0",
            "chunk:t_none_zero_norm",
        ]
    );
    // The baseline is plain hybrid: nearest first, dates ignored.
    assert_eq!(
        hybrid_snapshot(&retrieval.diagnostics.baseline),
        [
            "chunk:t_none_0",
            "chunk:t_day_10",
            "chunk:t_day_20",
            "chunk:t_year",
            "chunk:t_none_zero_norm",
            "chunk:t_day_opposite",
        ]
    );
}

// ---------------------------------------------------------------------------
// GRAPH_COMPLETION (brute-force triplet search)
// ---------------------------------------------------------------------------

/// `s` is the query's exact match. Its neighbours `a` (30°), `b` (60°), `z`
/// (zero-norm, distance 1) and `o` (170°, distance 1.985) and the edges
/// between them. Every node is in `Entity_name`.
///
/// With `with_nan`, `n` (a NaN vector) joins them, linked to `s` and `a`.
async fn triplet_store(with_nan: bool) -> (MockVectorDB, MockGraphDB) {
    let db = MockVectorDB::new();
    let entity = |name: &str, vector: Vec<f32>| {
        VectorPoint::new(id(name), vector).with_metadata("id", json!(id(name).to_string()))
    };
    let mut points = vec![
        entity("o", at(170.0)),
        entity("b", at(60.0)),
        entity("s", at(0.0)),
        entity("z", zero_norm()),
        entity("a", at(30.0)),
    ];
    let mut names = vec!["s", "a", "b", "z", "o"];
    let mut edges = vec![
        ("s", "a"),
        ("s", "o"),
        ("a", "b"),
        ("s", "z"),
        ("b", "o"),
        ("s", "b"),
    ];
    if with_nan {
        points.insert(2, entity("n", nan_vector()));
        names.push("n");
        edges.extend([("n", "a"), ("s", "n")]);
    }
    index(&db, "Entity", "name", points).await;
    let graph = MockGraphDB::new();
    for name in names {
        graph
            .add_node_raw(json!({"id": id(name).to_string(), "name": name}))
            .await
            .unwrap();
    }
    for (source, target) in edges {
        graph
            .add_edge(
                &id(source).to_string(),
                &id(target).to_string(),
                &format!("{source}_{target}"),
                None,
            )
            .await
            .unwrap();
    }
    (db, graph)
}

async fn triplet_order(
    db: &MockVectorDB,
    graph: &MockGraphDB,
    config: &GraphRetrievalConfig,
) -> Vec<String> {
    brute_force_triplet_search("q", db, &QueryAlongX, graph, config)
        .await
        .unwrap()
        .into_iter()
        .map(|edge| edge.relationship_name)
        .collect()
}

/// Every node is a vector-search hit; the triplets rank by summed distance.
#[tokio::test]
async fn graph_completion_ranks_triplets_by_vector_distance() {
    let (db, graph) = triplet_store(false).await;
    let config = GraphRetrievalConfig {
        top_k: 100,
        wide_search_top_k: 100,
        neighborhood_depth: Some(2),
        ..GraphRetrievalConfig::default()
    };
    assert_eq!(
        triplet_order(&db, &graph, &config).await,
        ["s_a", "s_b", "a_b", "s_z", "s_o", "b_o"]
    );
}

/// A NaN node's distance poisons its edges' scores, and triplet search ranks
/// a NaN score after every real one (equal NaN keys then break on the edge's
/// source id, here `n` before `s`). All nodes are hits
/// (`wide_search_top_k = 100`), so the adapter's own NaN placement, which
/// SDK-1123 moves, cannot change which nodes are seeds.
#[tokio::test]
async fn graph_completion_ranks_a_nan_node_s_triplets_last() {
    let (db, graph) = triplet_store(true).await;
    let config = GraphRetrievalConfig {
        top_k: 100,
        wide_search_top_k: 100,
        neighborhood_depth: Some(2),
        ..GraphRetrievalConfig::default()
    };
    assert_eq!(
        triplet_order(&db, &graph, &config).await,
        ["s_a", "s_b", "a_b", "s_z", "s_o", "b_o", "n_a", "s_n"]
    );
}

/// Only `s` is a hit (`wide_search_top_k = 1`): the neighbourhood expansion
/// gives every other node its distance through `score_by_ids`, and the
/// ranking is the same as when they were all hits.
#[tokio::test]
async fn graph_completion_neighbourhood_expansion_ranks_by_scored_ids() {
    let (db, graph) = triplet_store(false).await;
    let config = GraphRetrievalConfig {
        top_k: 100,
        wide_search_top_k: 1,
        neighborhood_depth: Some(2),
        ..GraphRetrievalConfig::default()
    };
    assert_eq!(
        triplet_order(&db, &graph, &config).await,
        ["s_a", "s_b", "a_b", "s_z", "s_o", "b_o"]
    );
}

// ---------------------------------------------------------------------------
// Global context prelude
// ---------------------------------------------------------------------------

/// The prelude names the bucket summaries nearest first, never the root:
/// `near` (10°), `mid` (70°), the zero-norm one, `far` (150°), the opposite
/// one, cut at `top_k = 4`.
#[tokio::test]
async fn global_context_prelude_names_the_nearest_summaries_first() {
    let root =
        GlobalContextSummary::new(Uuid::new_v4(), "the world", "ds".to_string(), 1, true, None);
    let graph = MockGraphDB::new();
    graph
        .add_node_raw(serde_json::to_value(&root).unwrap())
        .await
        .unwrap();

    for (adapter, db) in in_memory_stores() {
        let summary = |name: &str, vector: Vec<f32>| {
            VectorPoint::new(id(name), vector).with_metadata("text", json!(name))
        };
        index(
            db.as_ref(),
            GlobalContextSummary::TYPE,
            "text",
            vec![
                summary("far", at(150.0)),
                VectorPoint::new(root.base.id, at(0.0)).with_metadata("text", json!("the world")),
                summary("opposite", at(180.0)),
                summary("mid", at(70.0)),
                summary("zero_norm", zero_norm()),
                summary("near", at(10.0)),
            ],
        )
        .await;

        let prelude = build_global_context_prelude("q", 4, None, &graph, db.as_ref(), &QueryAlongX)
            .await
            .unwrap();
        assert_eq!(
            prelude,
            "World summary:\nthe world\n\nRelevant areas:\nnear\n\nmid\n\nzero_norm\n\nfar",
            "{adapter}"
        );
    }
}
