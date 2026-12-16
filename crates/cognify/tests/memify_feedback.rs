#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code — panics are acceptable failures"
)]
//! Stage 1 integration tests — `apply_feedback_weights_pipeline`.
#![cfg(feature = "testing")]

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use cognee_cognify::memify::feedback_weights::{
    EDGE_ID_DELIMITER, FEEDBACK_WEIGHTS_APPLIED_EDGE_IDS_KEY, FEEDBACK_WEIGHTS_APPLIED_KEY,
    FEEDBACK_WEIGHTS_APPLIED_NODE_IDS_KEY, FEEDBACK_WEIGHTS_APPLIED_SCORE_KEY,
    FEEDBACK_WEIGHTS_APPLIED_SOURCE_KEY, FEEDBACK_WEIGHTS_ATTEMPTS_KEY,
    FEEDBACK_WEIGHTS_MAX_ATTEMPTS, FEEDBACK_WEIGHTS_PRUNED_IDS_KEY, FeedbackApplyResult,
    FeedbackError, apply_feedback_weights, apply_feedback_weights_pipeline, extract_feedback_qas,
};
use cognee_graph::{
    EdgeData, EdgeKey, EdgeObjectMatch, GraphDBResult, GraphDBTrait, GraphNode, MockGraphDB,
    NodeData,
};
use cognee_session::{
    FsSessionStore, SessionManager, SessionQAUpdate, SessionStore, UsedGraphElementIds,
    qa_entry_uuid,
};
use cognee_utils::id_generation::generate_edge_object_id;
use serde_json::{Value, json};
use uuid::Uuid;

async fn add_node_with_weight(db: &MockGraphDB, id: &str, weight: f64) {
    db.add_node_raw(json!({
        "id": id,
        "name": id,
        "type": "Entity",
        "feedback_weight": weight,
    }))
    .await
    .unwrap();
}

fn make_store_and_manager() -> (
    tempfile::TempDir,
    Arc<dyn SessionStore>,
    Arc<SessionManager>,
) {
    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn SessionStore> = Arc::new(FsSessionStore::new(dir.path()));
    let manager = Arc::new(SessionManager::new(Arc::clone(&store)));
    (dir, store, manager)
}

async fn create_qa_with_feedback(
    store: &dyn SessionStore,
    manager: &SessionManager,
    session_id: &str,
    user_id: &str,
    node_ids: Vec<String>,
    edge_ids: Vec<String>,
    feedback_score: i32,
) -> String {
    let qa_id = store
        .create_qa_entry(session_id, Some(user_id), "Q", "A", None)
        .await
        .unwrap();
    manager
        .update_qa(
            Some(session_id),
            Some(user_id),
            &qa_id,
            SessionQAUpdate {
                feedback_score: Some(Some(feedback_score)),
                used_graph_element_ids: Some(Some(UsedGraphElementIds { node_ids, edge_ids })),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    qa_id
}

#[tokio::test]
async fn feedback_high_score_pushes_weights_up() {
    let (_dir, store, manager) = make_store_and_manager();
    let owner = Uuid::new_v4();
    let user_id = owner.to_string();
    let session_id = "sess-high";

    let graph = MockGraphDB::new();
    add_node_with_weight(&graph, "n1", 0.5).await;
    add_node_with_weight(&graph, "n2", 0.5).await;

    create_qa_with_feedback(
        store.as_ref(),
        manager.as_ref(),
        session_id,
        &user_id,
        vec!["n1".to_string(), "n2".to_string()],
        vec![],
        5,
    )
    .await;

    let res = apply_feedback_weights_pipeline(
        &[session_id.to_string()],
        owner,
        0.1,
        &graph,
        Arc::clone(&store),
        Arc::clone(&manager),
    )
    .await
    .unwrap();
    assert_eq!(res.processed, 1);
    assert_eq!(res.applied, 1);
    assert_eq!(res.skipped, 0);

    // Node weights should have moved towards 1.0. stream_update_weight(0.5, 1.0, 0.1) = 0.55
    let w1 = graph
        .get_node_feedback_weights(&["n1".to_string(), "n2".to_string()])
        .await
        .unwrap();
    assert_eq!(w1.len(), 2);
    for (_, v) in w1 {
        assert!((v - 0.55).abs() < 1e-9, "expected 0.55, got {v}");
    }
}

#[tokio::test]
async fn feedback_low_score_pushes_weights_down() {
    let (_dir, store, manager) = make_store_and_manager();
    let owner = Uuid::new_v4();
    let user_id = owner.to_string();
    let session_id = "sess-low";

    let graph = MockGraphDB::new();
    add_node_with_weight(&graph, "n1", 0.5).await;

    create_qa_with_feedback(
        store.as_ref(),
        manager.as_ref(),
        session_id,
        &user_id,
        vec!["n1".to_string()],
        vec![],
        1,
    )
    .await;

    let res = apply_feedback_weights_pipeline(
        &[session_id.to_string()],
        owner,
        0.1,
        &graph,
        Arc::clone(&store),
        Arc::clone(&manager),
    )
    .await
    .unwrap();
    assert_eq!(res.applied, 1);

    let w = graph
        .get_node_feedback_weights(&["n1".to_string()])
        .await
        .unwrap();
    let v = *w.get("n1").unwrap();
    // stream_update_weight(0.5, 0.0, 0.1) = 0.45
    assert!((v - 0.45).abs() < 1e-9, "expected 0.45, got {v}");
}

#[tokio::test]
async fn feedback_idempotent_second_run_skips() {
    let (_dir, store, manager) = make_store_and_manager();
    let owner = Uuid::new_v4();
    let user_id = owner.to_string();
    let session_id = "sess-idem";

    let graph = MockGraphDB::new();
    add_node_with_weight(&graph, "n1", 0.5).await;

    create_qa_with_feedback(
        store.as_ref(),
        manager.as_ref(),
        session_id,
        &user_id,
        vec!["n1".to_string()],
        vec![],
        5,
    )
    .await;

    let first = apply_feedback_weights_pipeline(
        &[session_id.to_string()],
        owner,
        0.1,
        &graph,
        Arc::clone(&store),
        Arc::clone(&manager),
    )
    .await
    .unwrap();
    assert_eq!(first.processed, 1);

    // Verify the memify_metadata was set.
    let entries = store
        .get_all_qa_entries(session_id, Some(&user_id))
        .await
        .unwrap();
    let meta = entries[0].memify_metadata.as_ref().expect("metadata set");
    assert_eq!(
        meta.get(FEEDBACK_WEIGHTS_APPLIED_KEY),
        Some(&serde_json::Value::Bool(true))
    );

    // Second run should skip.
    let second = apply_feedback_weights_pipeline(
        &[session_id.to_string()],
        owner,
        0.1,
        &graph,
        Arc::clone(&store),
        Arc::clone(&manager),
    )
    .await
    .unwrap();
    assert_eq!(second.processed, 0);
    assert_eq!(second.skipped, 1);
}

#[tokio::test]
async fn feedback_skips_entries_without_graph_ids() {
    let (_dir, store, manager) = make_store_and_manager();
    let owner = Uuid::new_v4();
    let user_id = owner.to_string();
    let session_id = "sess-noids";

    let graph = MockGraphDB::new();

    // Entry without used_graph_element_ids (not eligible)
    let _qa_id = store
        .create_qa_entry(session_id, Some(&user_id), "Q", "A", None)
        .await
        .unwrap();
    // Note: we left feedback_score and used_graph_element_ids as None
    // via create_qa_entry.

    let res = apply_feedback_weights_pipeline(
        &[session_id.to_string()],
        owner,
        0.1,
        &graph,
        Arc::clone(&store),
        Arc::clone(&manager),
    )
    .await
    .unwrap();
    assert_eq!(res.processed, 0);
    assert_eq!(res.skipped, 1);
}

#[tokio::test]
async fn feedback_skips_entries_with_invalid_score() {
    let (_dir, store, manager) = make_store_and_manager();
    let owner = Uuid::new_v4();
    let user_id = owner.to_string();
    let session_id = "sess-invalid";

    let graph = MockGraphDB::new();

    // Score 0 is invalid (must be 1-5)
    let qa_id = store
        .create_qa_entry(session_id, Some(&user_id), "Q", "A", None)
        .await
        .unwrap();
    manager
        .update_qa(
            Some(session_id),
            Some(&user_id),
            &qa_id,
            SessionQAUpdate {
                feedback_score: Some(Some(0)),
                used_graph_element_ids: Some(Some(UsedGraphElementIds {
                    node_ids: vec!["n1".into()],
                    edge_ids: vec![],
                })),
                ..Default::default()
            },
        )
        .await
        .unwrap();

    let res = apply_feedback_weights_pipeline(
        &[session_id.to_string()],
        owner,
        0.1,
        &graph,
        Arc::clone(&store),
        Arc::clone(&manager),
    )
    .await
    .unwrap();
    assert_eq!(res.processed, 0);
    assert_eq!(res.skipped, 1);
}

#[tokio::test]
async fn feedback_rejects_bad_alpha() {
    let (_dir, store, manager) = make_store_and_manager();
    let owner = Uuid::new_v4();
    let graph = MockGraphDB::new();

    let r1 = apply_feedback_weights_pipeline(
        &["s".to_string()],
        owner,
        0.0,
        &graph,
        Arc::clone(&store),
        Arc::clone(&manager),
    )
    .await;
    assert!(r1.is_err());

    let r2 = apply_feedback_weights_pipeline(
        &["s".to_string()],
        owner,
        1.1,
        &graph,
        Arc::clone(&store),
        Arc::clone(&manager),
    )
    .await;
    assert!(r2.is_err());
}

#[tokio::test]
async fn an_edge_id_the_graph_lacks_is_pruned_on_mock() {
    // MockGraphDB inherits the trait's default lookup by `edge_object_id`
    // (a scan of its edges); an id no edge has is pruned, so the row is
    // processed but not applied.
    let (_dir, store, manager) = make_store_and_manager();
    let owner = Uuid::new_v4();
    let user_id = owner.to_string();
    let session_id = "sess-edge";

    let graph = MockGraphDB::new();
    add_node_with_weight(&graph, "n1", 0.5).await;

    create_qa_with_feedback(
        store.as_ref(),
        manager.as_ref(),
        session_id,
        &user_id,
        vec!["n1".to_string()],
        vec![edge_id()],
        5,
    )
    .await;

    let res = apply_feedback_weights_pipeline(
        &[session_id.to_string()],
        owner,
        0.1,
        &graph,
        Arc::clone(&store),
        Arc::clone(&manager),
    )
    .await
    .unwrap();
    assert_eq!(res.processed, 1);
    assert_eq!(res.applied, 0);
    assert_eq!(res.elements_pruned, 1);
}

/// A graph double that delegates every required `GraphDBTrait` method to an
/// inner [`MockGraphDB`] but keeps edge `feedback_weight`s in a flat map keyed
/// by `edge_object_id` (Python's `InMemoryGraphWithWeights`), overriding the
/// edge lookup (`find_edges_by_object_id`) and the keyed weight read and
/// write the stage uses after it (the id is the key's source, see
/// [`store_key`]), so a test can fail edge writes or reads and count them. Delegation shape mirrors the
/// `ScriptedGraph` double in `build_truth_subspace.rs`.
struct EdgeStoreGraph {
    inner: MockGraphDB,
    edge_weights: Mutex<HashMap<String, f64>>,
    /// Edge writes to these ids report `false` (the graph has the edge but
    /// the write did not succeed).
    failing_edge_writes: Mutex<HashSet<String>>,
    /// Every edge read raises.
    edge_reads_raise: AtomicBool,
    /// Every node write batch, in call order.
    node_write_log: Mutex<Vec<HashMap<String, f64>>>,
    /// Every edge write batch, in call order.
    edge_write_log: Mutex<Vec<HashMap<String, f64>>>,
}

impl EdgeStoreGraph {
    fn new() -> Self {
        Self {
            inner: MockGraphDB::new(),
            edge_weights: Mutex::new(HashMap::new()),
            failing_edge_writes: Mutex::new(HashSet::new()),
            edge_reads_raise: AtomicBool::new(false),
            node_write_log: Mutex::new(Vec::new()),
            edge_write_log: Mutex::new(Vec::new()),
        }
    }

    fn seed_edge(&self, key: String, weight: f64) {
        // lock poison is unrecoverable
        self.edge_weights.lock().unwrap().insert(key, weight);
    }

    fn edge_weight(&self, key: &str) -> Option<f64> {
        // lock poison is unrecoverable
        self.edge_weights.lock().unwrap().get(key).copied()
    }
}

/// The key the double files an edge under: its `edge_object_id` as the
/// source, so the keyed reads and writes the stage makes map back to the id.
fn store_key(edge_object_id: &str) -> EdgeKey {
    (
        edge_object_id.to_string(),
        String::new(),
        "edge".to_string(),
    )
}

#[async_trait]
impl GraphDBTrait for EdgeStoreGraph {
    async fn find_edges_by_object_id(
        &self,
        edge_object_ids: &[String],
    ) -> GraphDBResult<HashMap<String, EdgeObjectMatch>> {
        if self.edge_reads_raise.load(Ordering::SeqCst) {
            return Err(cognee_graph::GraphDBError::QueryError(
                "edge read failed".to_string(),
            ));
        }
        // lock poison is unrecoverable
        let store = self.edge_weights.lock().unwrap();
        Ok(edge_object_ids
            .iter()
            .filter_map(|id| {
                store.get(id).map(|weight| {
                    (
                        id.clone(),
                        EdgeObjectMatch {
                            key: store_key(id),
                            feedback_weight: *weight,
                            stored_object_id: true,
                        },
                    )
                })
            })
            .collect())
    }

    async fn get_edge_feedback_weights_by_key(
        &self,
        keys: &[EdgeKey],
    ) -> GraphDBResult<HashMap<EdgeKey, f64>> {
        if self.edge_reads_raise.load(Ordering::SeqCst) {
            return Err(cognee_graph::GraphDBError::QueryError(
                "edge read failed".to_string(),
            ));
        }
        // lock poison is unrecoverable
        let store = self.edge_weights.lock().unwrap();
        Ok(keys
            .iter()
            .filter_map(|key| store.get(&key.0).map(|weight| (key.clone(), *weight)))
            .collect())
    }

    async fn set_edge_feedback_weights_by_key(
        &self,
        updates: &HashMap<EdgeKey, f64>,
    ) -> GraphDBResult<HashMap<EdgeKey, bool>> {
        let by_id: HashMap<String, f64> = updates
            .iter()
            .map(|(key, weight)| (key.0.clone(), *weight))
            .collect();
        // lock poison is unrecoverable
        self.edge_write_log.lock().unwrap().push(by_id);
        // lock poison is unrecoverable
        let failing = self.failing_edge_writes.lock().unwrap();
        // lock poison is unrecoverable
        let mut store = self.edge_weights.lock().unwrap();
        let mut out = HashMap::new();
        for (key, w) in updates {
            if failing.contains(&key.0) || !store.contains_key(&key.0) {
                out.insert(key.clone(), false);
                continue;
            }
            store.insert(key.0.clone(), *w);
            out.insert(key.clone(), true);
        }
        Ok(out)
    }

    async fn set_node_feedback_weights(
        &self,
        updates: &HashMap<String, f64>,
    ) -> GraphDBResult<HashMap<String, bool>> {
        // lock poison is unrecoverable
        self.node_write_log.lock().unwrap().push(updates.clone());
        self.inner.set_node_feedback_weights(updates).await
    }

    // --- everything below just delegates to the inner MockGraphDB ---
    async fn get_filtered_graph_data(
        &self,
        filters: &HashMap<Cow<'static, str>, Vec<Value>>,
    ) -> GraphDBResult<(Vec<GraphNode>, Vec<EdgeData>)> {
        self.inner.get_filtered_graph_data(filters).await
    }
    async fn initialize(&self) -> GraphDBResult<()> {
        self.inner.initialize().await
    }
    async fn is_empty(&self) -> GraphDBResult<bool> {
        self.inner.is_empty().await
    }
    async fn query(
        &self,
        q: &str,
        params: Option<HashMap<Cow<'static, str>, Value>>,
    ) -> GraphDBResult<Vec<Vec<Value>>> {
        self.inner.query(q, params).await
    }
    async fn delete_graph(&self) -> GraphDBResult<()> {
        self.inner.delete_graph().await
    }
    async fn has_node(&self, id: &str) -> GraphDBResult<bool> {
        self.inner.has_node(id).await
    }
    async fn add_node_raw(&self, node: Value) -> GraphDBResult<()> {
        self.inner.add_node_raw(node).await
    }
    async fn add_nodes_raw(&self, nodes: Vec<Value>) -> GraphDBResult<()> {
        self.inner.add_nodes_raw(nodes).await
    }
    async fn delete_node(&self, id: &str) -> GraphDBResult<()> {
        self.inner.delete_node(id).await
    }
    async fn delete_nodes(&self, ids: &[String]) -> GraphDBResult<()> {
        self.inner.delete_nodes(ids).await
    }
    async fn get_node(&self, id: &str) -> GraphDBResult<Option<NodeData>> {
        self.inner.get_node(id).await
    }
    async fn get_nodes(&self, ids: &[String]) -> GraphDBResult<Vec<NodeData>> {
        self.inner.get_nodes(ids).await
    }
    async fn has_edge(&self, s: &str, t: &str, r: &str) -> GraphDBResult<bool> {
        self.inner.has_edge(s, t, r).await
    }
    async fn has_edges(&self, edges: &[EdgeData]) -> GraphDBResult<Vec<EdgeData>> {
        self.inner.has_edges(edges).await
    }
    async fn add_edge(
        &self,
        s: &str,
        t: &str,
        r: &str,
        p: Option<HashMap<Cow<'static, str>, Value>>,
    ) -> GraphDBResult<()> {
        self.inner.add_edge(s, t, r, p).await
    }
    async fn add_edges(&self, edges: &[EdgeData]) -> GraphDBResult<()> {
        self.inner.add_edges(edges).await
    }
    async fn get_edges(&self, id: &str) -> GraphDBResult<Vec<EdgeData>> {
        self.inner.get_edges(id).await
    }
    async fn get_neighbors(&self, id: &str) -> GraphDBResult<Vec<NodeData>> {
        self.inner.get_neighbors(id).await
    }
    async fn get_connections(
        &self,
        id: &str,
    ) -> GraphDBResult<Vec<(NodeData, HashMap<Cow<'static, str>, Value>, NodeData)>> {
        self.inner.get_connections(id).await
    }
    async fn get_graph_data(&self) -> GraphDBResult<(Vec<GraphNode>, Vec<EdgeData>)> {
        self.inner.get_graph_data().await
    }
    async fn get_graph_metrics(
        &self,
        include_optional: bool,
    ) -> GraphDBResult<HashMap<Cow<'static, str>, Value>> {
        self.inner.get_graph_metrics(include_optional).await
    }
    async fn get_nodeset_subgraph(
        &self,
        node_type: &str,
        node_names: &[String],
        op: &str,
    ) -> GraphDBResult<(Vec<GraphNode>, Vec<EdgeData>)> {
        self.inner
            .get_nodeset_subgraph(node_type, node_names, op)
            .await
    }
    async fn get_neighborhood(
        &self,
        node_ids: &[String],
        depth: usize,
    ) -> GraphDBResult<(Vec<GraphNode>, Vec<EdgeData>)> {
        self.inner.get_neighborhood(node_ids, depth).await
    }
}

#[tokio::test]
async fn a_legacy_edge_id_moves_the_edge_its_triple_names() {
    let (_dir, store, manager) = make_store_and_manager();
    let owner = Uuid::new_v4();
    let user_id = owner.to_string();
    let session_id = "sess-edge-success";

    // Graph double with real edge-weight storage, seeded at 0.5. The row
    // holds the legacy `src|||tgt|||rel` id an earlier Rust release
    // recorded; it addresses the edge whose object id that triple generates.
    let graph = EdgeStoreGraph::new();
    let edge_key = generate_edge_object_id("src", "tgt", "rel").to_string();
    graph.seed_edge(edge_key.clone(), 0.5);

    let edge_id = format!("src{EDGE_ID_DELIMITER}tgt{EDGE_ID_DELIMITER}rel");
    create_qa_with_feedback(
        store.as_ref(),
        manager.as_ref(),
        session_id,
        &user_id,
        vec![],
        vec![edge_id],
        5,
    )
    .await;

    let res = apply_feedback_weights_pipeline(
        &[session_id.to_string()],
        owner,
        0.1,
        &graph,
        Arc::clone(&store),
        Arc::clone(&manager),
    )
    .await
    .unwrap();

    assert_eq!(res.processed, 1);
    assert_eq!(res.applied, 1);
    assert_eq!(res.skipped, 0);

    // Score 5 -> normalized 1.0; stream_update_weight(0.5, 1.0, 0.1) = 0.55.
    let w = graph.edge_weight(&edge_key).expect("edge weight present");
    assert!((w - 0.55).abs() < 1e-9, "expected 0.55, got {w}");

    // The QA entry is marked applied (success=true) so a second run skips it.
    let entries = store
        .get_all_qa_entries(session_id, Some(&user_id))
        .await
        .unwrap();
    let meta = entries[0].memify_metadata.as_ref().expect("metadata set");
    assert_eq!(
        meta.get(FEEDBACK_WEIGHTS_APPLIED_KEY),
        Some(&serde_json::Value::Bool(true))
    );
    // The bookkeeping records the object id, not the legacy spelling.
    assert_eq!(
        meta[FEEDBACK_WEIGHTS_APPLIED_EDGE_IDS_KEY],
        json!([edge_key])
    );
}

// ---------------------------------------------------------------------------
// Row bookkeeping (Python `test_apply_feedback_weights.py`): implicit ratings,
// retries, the attempt cap, re-rating, pruned ids and graph errors.
// ---------------------------------------------------------------------------

const SESSION: &str = "sess-rows";

/// The `edge_object_id` of the row's edge, as a retriever records it.
fn edge_id() -> String {
    generate_edge_object_id("src", "tgt", "rel").to_string()
}

/// The key the [`EdgeStoreGraph`] keeps that edge's weight under: its id.
fn edge_key() -> String {
    edge_id()
}

struct Rows {
    _dir: tempfile::TempDir,
    store: Arc<dyn SessionStore>,
    manager: Arc<SessionManager>,
    owner: Uuid,
    user_id: String,
}

impl Rows {
    fn new() -> Self {
        let (dir, store, manager) = make_store_and_manager();
        let owner = Uuid::new_v4();
        Self {
            _dir: dir,
            store,
            manager,
            owner,
            user_id: owner.to_string(),
        }
    }

    /// A QA entry using `node_ids` and `edge_ids`, with no rating yet.
    async fn qa(&self, node_ids: &[&str], edge_ids: &[String]) -> String {
        let qa_id = self
            .store
            .create_qa_entry(SESSION, Some(&self.user_id), "Q", "A", None)
            .await
            .unwrap();
        self.manager
            .update_qa(
                Some(SESSION),
                Some(&self.user_id),
                &qa_id,
                SessionQAUpdate {
                    used_graph_element_ids: Some(Some(UsedGraphElementIds {
                        node_ids: node_ids.iter().map(|id| id.to_string()).collect(),
                        edge_ids: edge_ids.to_vec(),
                    })),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        qa_id
    }

    /// The user's own rating, resetting the done flag as `add_feedback` does.
    async fn rate(&self, qa_id: &str, score: i32) {
        self.manager
            .add_feedback(
                Some(SESSION),
                Some(&self.user_id),
                qa_id,
                Some("text"),
                Some(score),
            )
            .await
            .unwrap();
    }

    /// The feedback row the next turn's analysis stores for `qa_id`.
    async fn implicit_rating(&self, qa_id: &str, rating: i32) {
        let row = json!({
            "id": Uuid::new_v4().to_string(),
            "kind": "feedback",
            "raw_text": "thanks",
            "referenced_qa_ids": [qa_id],
            "referenced_qa_rating": rating,
        });
        self.manager
            .create_session_context_entry(
                Some(SESSION),
                Some(&self.user_id),
                row.as_object().unwrap().clone(),
            )
            .await
            .unwrap();
    }

    /// Rewrite the stored `qa_id` of `qa_id` to `foreign`, as a foreign writer
    /// (Python accepts any caller-supplied `qa_id`) would have stored it.
    /// Returns the id the store now reads the entry back as.
    fn rewrite_qa_id(&self, qa_id: &str, foreign: &str) -> String {
        let path = self
            ._dir
            .path()
            .join(&self.user_id)
            .join(format!("{SESSION}.json"));
        let mut entries: Vec<Value> =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let entry = entries
            .iter_mut()
            .find(|entry| entry["qa_id"] == json!(qa_id))
            .unwrap();
        entry["qa_id"] = json!(foreign);
        std::fs::write(&path, serde_json::to_string_pretty(&entries).unwrap()).unwrap();
        qa_entry_uuid(foreign).to_string()
    }

    async fn run(&self, graph: &dyn GraphDBTrait, alpha: f64) -> FeedbackApplyResult {
        apply_feedback_weights_pipeline(
            &[SESSION.to_string()],
            self.owner,
            alpha,
            graph,
            Arc::clone(&self.store),
            Arc::clone(&self.manager),
        )
        .await
        .unwrap()
    }

    async fn set_meta(&self, qa_id: &str, key: &str, value: Value) {
        self.manager
            .update_qa(
                Some(SESSION),
                Some(&self.user_id),
                qa_id,
                SessionQAUpdate {
                    memify_metadata: Some(Some(HashMap::from([(key.to_string(), value)]))),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
    }

    async fn meta(&self, qa_id: &str) -> HashMap<String, Value> {
        self.store
            .get_all_qa_entries(SESSION, Some(&self.user_id))
            .await
            .unwrap()
            .into_iter()
            .find(|entry| entry.id.to_string() == qa_id)
            .and_then(|entry| entry.memify_metadata)
            .unwrap_or_default()
    }
}

async fn node_weight(graph: &dyn GraphDBTrait, id: &str) -> f64 {
    graph
        .get_node_feedback_weights(&[id.to_string()])
        .await
        .unwrap()[id]
}

/// Node `n1` and edge [`edge_id`] at 0.5.
async fn graph_with_n1_and_e1() -> EdgeStoreGraph {
    let graph = EdgeStoreGraph::new();
    add_node_with_weight(&graph.inner, "n1", 0.5).await;
    graph.seed_edge(edge_key(), 0.5);
    graph
}

fn approx(a: f64, b: f64) {
    assert!((a - b).abs() < 1e-9, "expected {b}, got {a}");
}

#[tokio::test]
async fn implicit_rating_moves_weights_at_half_alpha() {
    let rows = Rows::new();
    let graph = graph_with_n1_and_e1().await;
    let qa = rows.qa(&["n1"], &[edge_id()]).await;
    rows.implicit_rating(&qa, 5).await;

    let result = rows.run(&graph, 0.1).await;

    assert_eq!((result.processed, result.applied), (1, 1));
    approx(node_weight(&graph, "n1").await, 0.525);
    approx(graph.edge_weight(&edge_key()).unwrap(), 0.525);
    let meta = rows.meta(&qa).await;
    assert_eq!(meta[FEEDBACK_WEIGHTS_APPLIED_SOURCE_KEY], json!("implicit"));
    assert_eq!(meta[FEEDBACK_WEIGHTS_APPLIED_SCORE_KEY], json!(5));
    assert_eq!(meta[FEEDBACK_WEIGHTS_APPLIED_KEY], json!(true));
}

/// An implicit rating of a row whose `qa_id` was written by a foreign writer
/// finds it however either side spelled the id; the bookkeeping is saved.
async fn assert_foreign_qa_id_gets_its_implicit_rating(
    foreign: impl Fn(&str) -> String,
    referenced: impl Fn(&str) -> String,
) {
    let rows = Rows::new();
    let graph = graph_with_n1_and_e1().await;
    let qa = rows.qa(&["n1"], &[edge_id()]).await;
    let stored = foreign(&qa);
    let read_back = rows.rewrite_qa_id(&qa, &stored);
    rows.implicit_rating(&referenced(&stored), 5).await;

    let result = rows.run(&graph, 0.1).await;

    assert_eq!((result.processed, result.applied), (1, 1), "{stored}");
    approx(node_weight(&graph, "n1").await, 0.525);
    let meta = rows.meta(&read_back).await;
    assert_eq!(meta[FEEDBACK_WEIGHTS_APPLIED_SOURCE_KEY], json!("implicit"));
    assert_eq!(meta[FEEDBACK_WEIGHTS_APPLIED_KEY], json!(true));

    // Done: a second run neither re-collects nor moves it again.
    let again = rows.run(&graph, 0.1).await;
    assert_eq!(again.processed, 0);
    approx(node_weight(&graph, "n1").await, 0.525);
}

#[tokio::test]
async fn implicit_rating_finds_an_uppercase_uuid_qa_id() {
    // Stored uppercase, referenced uppercase.
    assert_foreign_qa_id_gets_its_implicit_rating(str::to_uppercase, str::to_string).await;
    // Stored uppercase, referenced in the canonical lowercase spelling.
    assert_foreign_qa_id_gets_its_implicit_rating(str::to_uppercase, str::to_lowercase).await;
    // Stored lowercase, referenced uppercase and without hyphens.
    assert_foreign_qa_id_gets_its_implicit_rating(str::to_string, |id| {
        id.to_uppercase().replace('-', "")
    })
    .await;
}

#[tokio::test]
async fn implicit_rating_finds_a_non_uuid_qa_id_written_by_python() {
    assert_foreign_qa_id_gets_its_implicit_rating(
        |_| "qa-python-turn-1".to_string(),
        str::to_string,
    )
    .await;
}

#[tokio::test]
async fn explicit_rating_moves_weights_at_full_alpha_and_beats_implicit() {
    let rows = Rows::new();
    let graph = graph_with_n1_and_e1().await;
    let qa = rows.qa(&["n1"], &[]).await;
    rows.implicit_rating(&qa, 5).await;
    rows.rate(&qa, 1).await;

    rows.run(&graph, 0.1).await;

    // Explicit score 1 at full alpha: 0.5 + 0.1 * (0 - 0.5).
    approx(node_weight(&graph, "n1").await, 0.45);
    let meta = rows.meta(&qa).await;
    assert_eq!(meta[FEEDBACK_WEIGHTS_APPLIED_SOURCE_KEY], json!("explicit"));
    assert_eq!(meta[FEEDBACK_WEIGHTS_APPLIED_SCORE_KEY], json!(1));
}

#[tokio::test]
async fn explicit_rerating_after_an_implicit_one_reapplies_at_full_alpha() {
    let rows = Rows::new();
    let graph = graph_with_n1_and_e1().await;
    let qa = rows.qa(&["n1"], &[]).await;
    rows.implicit_rating(&qa, 5).await;

    rows.run(&graph, 0.1).await;
    approx(node_weight(&graph, "n1").await, 0.525); // half alpha

    // Same score, now explicit: new information, so it re-applies.
    rows.rate(&qa, 5).await;
    let second = rows.run(&graph, 0.1).await;

    assert_eq!((second.processed, second.applied), (1, 1));
    approx(node_weight(&graph, "n1").await, 0.5725); // full alpha from 0.525
    let meta = rows.meta(&qa).await;
    assert_eq!(meta[FEEDBACK_WEIGHTS_APPLIED_SOURCE_KEY], json!("explicit"));
    // Restarted: this is the first attempt of the new rating.
    assert_eq!(meta[FEEDBACK_WEIGHTS_ATTEMPTS_KEY], json!(1));
}

#[tokio::test]
async fn rerating_with_another_score_starts_the_row_over() {
    let rows = Rows::new();
    let graph = graph_with_n1_and_e1().await;
    let qa = rows.qa(&["n1"], &[edge_id()]).await;
    rows.rate(&qa, 5).await;
    rows.run(&graph, 0.1).await;
    approx(node_weight(&graph, "n1").await, 0.55);

    rows.rate(&qa, 1).await;
    let second = rows.run(&graph, 0.1).await;

    assert_eq!(second.applied, 1);
    approx(node_weight(&graph, "n1").await, 0.495);
    approx(graph.edge_weight(&edge_key()).unwrap(), 0.495);
    assert_eq!(
        rows.meta(&qa).await[FEEDBACK_WEIGHTS_ATTEMPTS_KEY],
        json!(1)
    );
}

#[tokio::test]
async fn the_same_rating_with_a_reset_flag_moves_nothing_again() {
    let rows = Rows::new();
    let graph = graph_with_n1_and_e1().await;
    let qa = rows.qa(&["n1"], &[edge_id()]).await;
    rows.rate(&qa, 5).await;
    rows.run(&graph, 0.1).await;

    rows.rate(&qa, 5).await; // resets the done flag, same score and source
    let second = rows.run(&graph, 0.1).await;

    assert_eq!((second.processed, second.applied), (1, 1));
    assert_eq!(second.elements_moved, 0);
    approx(node_weight(&graph, "n1").await, 0.55);
    assert_eq!(graph.node_write_log.lock().unwrap().len(), 1);
    assert_eq!(
        rows.meta(&qa).await[FEEDBACK_WEIGHTS_APPLIED_KEY],
        json!(true)
    );
}

#[tokio::test]
async fn a_retry_moves_only_the_ids_that_did_not_move() {
    let rows = Rows::new();
    let graph = graph_with_n1_and_e1().await;
    graph.failing_edge_writes.lock().unwrap().insert(edge_key());
    let qa = rows.qa(&["n1"], &[edge_id()]).await;
    rows.rate(&qa, 5).await;

    let first = rows.run(&graph, 0.1).await;
    assert_eq!(
        (first.processed, first.applied, first.elements_failed),
        (1, 0, 1)
    );
    let meta = rows.meta(&qa).await;
    assert_eq!(meta[FEEDBACK_WEIGHTS_APPLIED_KEY], json!(false));
    assert_eq!(meta[FEEDBACK_WEIGHTS_APPLIED_NODE_IDS_KEY], json!(["n1"]));
    assert_eq!(meta[FEEDBACK_WEIGHTS_APPLIED_EDGE_IDS_KEY], json!([]));
    assert_eq!(meta[FEEDBACK_WEIGHTS_ATTEMPTS_KEY], json!(1));

    graph.failing_edge_writes.lock().unwrap().clear();
    let second = rows.run(&graph, 0.1).await;
    assert_eq!((second.processed, second.applied), (1, 1));
    let meta = rows.meta(&qa).await;
    assert_eq!(meta[FEEDBACK_WEIGHTS_APPLIED_KEY], json!(true));
    assert_eq!(
        meta[FEEDBACK_WEIGHTS_APPLIED_EDGE_IDS_KEY],
        json!([edge_id()])
    );
    assert_eq!(meta[FEEDBACK_WEIGHTS_ATTEMPTS_KEY], json!(2));
    // n1 moved once across both runs; the edge moved once, on the retry.
    approx(node_weight(&graph, "n1").await, 0.55);
    approx(graph.edge_weight(&edge_key()).unwrap(), 0.55);
    assert_eq!(graph.node_write_log.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn a_row_is_done_after_the_attempt_cap() {
    let rows = Rows::new();
    let graph = graph_with_n1_and_e1().await;
    graph.failing_edge_writes.lock().unwrap().insert(edge_key());
    let qa = rows.qa(&["n1"], &[edge_id()]).await;
    rows.rate(&qa, 5).await;

    let mut processed = Vec::new();
    for _ in 0..=FEEDBACK_WEIGHTS_MAX_ATTEMPTS {
        let result = rows.run(&graph, 0.1).await;
        assert_eq!(result.applied, 0);
        processed.push(result.processed);
    }

    assert_eq!(processed, vec![1, 1, 1, 0], "the capped row is not retried");
    let meta = rows.meta(&qa).await;
    assert_eq!(meta[FEEDBACK_WEIGHTS_APPLIED_KEY], json!(true)); // sealed by the cap
    assert_eq!(
        meta[FEEDBACK_WEIGHTS_ATTEMPTS_KEY],
        json!(FEEDBACK_WEIGHTS_MAX_ATTEMPTS)
    );
    assert_eq!(meta[FEEDBACK_WEIGHTS_APPLIED_EDGE_IDS_KEY], json!([]));
    approx(node_weight(&graph, "n1").await, 0.55);
    assert_eq!(graph.node_write_log.lock().unwrap().len(), 1);
    assert_eq!(
        graph.edge_write_log.lock().unwrap().len(),
        FEEDBACK_WEIGHTS_MAX_ATTEMPTS as usize
    );
}

#[tokio::test]
async fn pruned_ids_keep_the_row_pending_until_the_cap() {
    let rows = Rows::new();
    let graph = graph_with_n1_and_e1().await;
    let qa = rows.qa(&["n1", "n_deleted"], &[edge_id()]).await;
    rows.rate(&qa, 5).await;

    let mut results = Vec::new();
    for _ in 0..=FEEDBACK_WEIGHTS_MAX_ATTEMPTS {
        results.push(rows.run(&graph, 0.1).await);
    }

    // Each surviving element moved exactly once.
    approx(node_weight(&graph, "n1").await, 0.55);
    approx(graph.edge_weight(&edge_key()).unwrap(), 0.55);
    assert_eq!(graph.node_write_log.lock().unwrap().len(), 1);
    assert_eq!(graph.edge_write_log.lock().unwrap().len(), 1);
    assert!(results.iter().all(|r| r.applied == 0));
    let processed: Vec<usize> = results.iter().map(|r| r.processed).collect();
    let skipped: Vec<usize> = results.iter().map(|r| r.skipped).collect();
    assert_eq!(processed, vec![1, 1, 1, 0]);
    assert_eq!(skipped, vec![0, 0, 0, 1]);
    assert_eq!(results[0].elements_pruned, 1);
    let meta = rows.meta(&qa).await;
    assert_eq!(meta[FEEDBACK_WEIGHTS_APPLIED_KEY], json!(true));
    assert_eq!(meta[FEEDBACK_WEIGHTS_APPLIED_NODE_IDS_KEY], json!(["n1"]));
    assert_eq!(meta[FEEDBACK_WEIGHTS_PRUNED_IDS_KEY], json!(["n_deleted"]));
}

#[tokio::test]
async fn ids_pruned_in_one_graph_are_consumed_by_the_graph_that_has_them() {
    let rows = Rows::new();
    let graph_a = EdgeStoreGraph::new(); // has n1, no edge
    add_node_with_weight(&graph_a.inner, "n1", 0.5).await;
    let graph_b = EdgeStoreGraph::new(); // has the edge, no n1
    graph_b.seed_edge(edge_key(), 0.5);
    let qa = rows.qa(&["n1"], &[edge_id()]).await;
    rows.rate(&qa, 5).await;

    let first = rows.run(&graph_a, 0.1).await;
    assert_eq!(first.applied, 0);
    assert_eq!(
        rows.meta(&qa).await[FEEDBACK_WEIGHTS_APPLIED_KEY],
        json!(false)
    );

    let second = rows.run(&graph_b, 0.1).await;
    assert_eq!(second.applied, 1);
    let meta = rows.meta(&qa).await;
    assert_eq!(meta[FEEDBACK_WEIGHTS_APPLIED_KEY], json!(true));
    assert_eq!(
        meta[FEEDBACK_WEIGHTS_APPLIED_EDGE_IDS_KEY],
        json!([edge_id()])
    );
    approx(graph_b.edge_weight(&edge_key()).unwrap(), 0.55);
    // n1 moved once, in graph A; B never re-applied it.
    approx(node_weight(&graph_a, "n1").await, 0.55);
    assert!(graph_b.node_write_log.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_graph_error_persists_the_bookkeeping_and_the_batch_continues() {
    let rows = Rows::new();
    let graph = graph_with_n1_and_e1().await;
    add_node_with_weight(&graph.inner, "n2", 0.5).await;
    graph.edge_reads_raise.store(true, Ordering::SeqCst);
    let q1 = rows.qa(&["n1"], &[edge_id()]).await;
    rows.rate(&q1, 5).await;
    // q2 has no edge ids, so the raising edge read never runs for it.
    let q2 = rows.qa(&["n2"], &[]).await;
    rows.rate(&q2, 5).await;

    let result = rows.run(&graph, 0.1).await;

    // q1: the node write is persisted despite the raise; attempt counted; not done.
    let meta = rows.meta(&q1).await;
    assert_eq!(meta[FEEDBACK_WEIGHTS_APPLIED_KEY], json!(false));
    assert_eq!(meta[FEEDBACK_WEIGHTS_APPLIED_NODE_IDS_KEY], json!(["n1"]));
    assert_eq!(meta[FEEDBACK_WEIGHTS_ATTEMPTS_KEY], json!(1));
    approx(node_weight(&graph, "n1").await, 0.55);
    // q2 still processed: the batch survived q1's failure.
    assert_eq!(
        rows.meta(&q2).await[FEEDBACK_WEIGHTS_APPLIED_KEY],
        json!(true)
    );
    assert_eq!((result.processed, result.applied), (1, 1));
    assert_eq!((result.skipped, result.errored), (1, 1));
    // q1's partial work still counts: n1 moved, the unattempted edge failed.
    assert_eq!(result.done, 1); // q2 only; q1 is pending
    assert_eq!(result.elements_moved, 2); // n1 and n2
    assert_eq!(result.elements_failed, 1);

    // A retry of q1 does not move n1 again; the unattempted edge keeps failing.
    rows.run(&graph, 0.1).await;
    approx(node_weight(&graph, "n1").await, 0.55);
    assert_eq!(graph.node_write_log.lock().unwrap().len(), 2); // n1 once, n2 once
    assert_eq!(
        rows.meta(&q1).await[FEEDBACK_WEIGHTS_ATTEMPTS_KEY],
        json!(2)
    );
}

#[tokio::test]
async fn repeated_graph_errors_trip_the_attempt_cap() {
    let rows = Rows::new();
    let graph = graph_with_n1_and_e1().await;
    graph.edge_reads_raise.store(true, Ordering::SeqCst);
    let qa = rows.qa(&["n1"], &[edge_id()]).await;
    rows.rate(&qa, 5).await;

    let mut results = Vec::new();
    for _ in 0..=FEEDBACK_WEIGHTS_MAX_ATTEMPTS {
        results.push(rows.run(&graph, 0.1).await);
    }

    // The run that seals the row counts it done, though it raised.
    let done: Vec<usize> = results.iter().map(|r| r.done).collect();
    assert_eq!(done, vec![0, 0, 1, 0]);
    let failed: Vec<usize> = results.iter().map(|r| r.elements_failed).collect();
    assert_eq!(failed, vec![1, 1, 1, 0]);
    let moved: Vec<usize> = results.iter().map(|r| r.elements_moved).collect();
    assert_eq!(moved, vec![1, 0, 0, 0]);
    assert!(results[..3].iter().all(|r| r.errored == 1));
    let meta = rows.meta(&qa).await;
    assert_eq!(meta[FEEDBACK_WEIGHTS_APPLIED_KEY], json!(true)); // sealed by the cap
    assert_eq!(
        meta[FEEDBACK_WEIGHTS_ATTEMPTS_KEY],
        json!(FEEDBACK_WEIGHTS_MAX_ATTEMPTS)
    );
}

#[tokio::test]
async fn a_rated_row_without_ids_is_marked_done_and_touches_no_weights() {
    let rows = Rows::new();
    let graph = graph_with_n1_and_e1().await;
    let qa = rows.qa(&[], &[]).await;
    rows.rate(&qa, 5).await;

    let result = rows.run(&graph, 0.1).await;

    assert_eq!(
        (result.processed, result.applied, result.skipped),
        (0, 0, 1)
    );
    assert_eq!(result.done, 1);
    // Only the done marker is written, and `true`: the row is never rescanned.
    let meta = rows.meta(&qa).await;
    assert_eq!(meta[FEEDBACK_WEIGHTS_APPLIED_KEY], json!(true));
    assert!(!meta.contains_key(FEEDBACK_WEIGHTS_ATTEMPTS_KEY));
    approx(node_weight(&graph, "n1").await, 0.5);
    approx(graph.edge_weight(&edge_key()).unwrap(), 0.5);
}

#[tokio::test]
async fn a_write_only_touches_this_stages_keys() {
    let rows = Rows::new();
    let graph = graph_with_n1_and_e1().await;
    let qa = rows.qa(&["n1"], &[]).await;
    rows.rate(&qa, 5).await;
    // Another stage's flag starts false in the snapshot the scan reads...
    rows.set_meta(&qa, "preference_weights_applied", json!(false))
        .await;
    let extraction = extract_feedback_qas(
        &[SESSION.to_string()],
        &rows.user_id,
        &*rows.store,
        &rows.manager,
    )
    .await
    .unwrap();
    assert_eq!(
        extraction.items[0].memify_metadata["preference_weights_applied"],
        json!(false)
    );
    // ...and is set to true after the scan: writing the stale snapshot back
    // would clobber it.
    rows.set_meta(&qa, "preference_weights_applied", json!(true))
        .await;

    apply_feedback_weights(&extraction.items, 0.1, &rows.user_id, &graph, &rows.manager)
        .await
        .unwrap();

    let meta = rows.meta(&qa).await;
    assert_eq!(meta["preference_weights_applied"], json!(true));
    assert_eq!(meta[FEEDBACK_WEIGHTS_APPLIED_KEY], json!(true));
}

#[tokio::test]
async fn empty_session_ids_are_rejected() {
    let rows = Rows::new();
    let graph = graph_with_n1_and_e1().await;
    for ids in [
        vec![],
        vec![String::new()],
        vec![SESSION.to_string(), String::new()],
    ] {
        let result = apply_feedback_weights_pipeline(
            &ids,
            rows.owner,
            0.1,
            &graph,
            Arc::clone(&rows.store),
            Arc::clone(&rows.manager),
        )
        .await;
        assert!(
            matches!(result, Err(FeedbackError::InvalidSessionIds)),
            "{ids:?}"
        );
    }
}

// ---------------------------------------------------------------------------
// Edges by `edge_object_id` (SDK-1476): the legacy id form, a missing
// weight, and cognify -> rated answer -> moved edge weight on real graphs.
// ---------------------------------------------------------------------------

/// A row whose bookkeeping an earlier release wrote with the legacy
/// `src|||tgt|||rel` id: the id is mapped on both sides, so a reset flag with
/// the same rating moves nothing again.
#[tokio::test]
async fn a_legacy_id_already_applied_is_not_moved_again() {
    let rows = Rows::new();
    let graph = graph_with_n1_and_e1().await;
    let legacy = format!("src{EDGE_ID_DELIMITER}tgt{EDGE_ID_DELIMITER}rel");
    let qa = rows.qa(&["n1"], std::slice::from_ref(&legacy)).await;
    rows.rate(&qa, 5).await;
    for (key, value) in [
        (FEEDBACK_WEIGHTS_APPLIED_NODE_IDS_KEY, json!(["n1"])),
        (FEEDBACK_WEIGHTS_APPLIED_EDGE_IDS_KEY, json!([legacy])),
        (FEEDBACK_WEIGHTS_APPLIED_SCORE_KEY, json!(5)),
        (FEEDBACK_WEIGHTS_APPLIED_SOURCE_KEY, json!("explicit")),
        (FEEDBACK_WEIGHTS_ATTEMPTS_KEY, json!(1)),
    ] {
        rows.set_meta(&qa, key, value).await;
    }

    let result = rows.run(&graph, 0.1).await;

    assert_eq!((result.processed, result.applied), (1, 1));
    assert_eq!(result.elements_moved, 0);
    approx(graph.edge_weight(&edge_key()).unwrap(), 0.5);
    assert!(graph.edge_write_log.lock().unwrap().is_empty());
    assert_eq!(
        rows.meta(&qa).await[FEEDBACK_WEIGHTS_APPLIED_EDGE_IDS_KEY],
        json!([edge_id()])
    );
}

/// Python reads an edge without a `feedback_weight` as 0.5
/// (`ladybug/adapter.py` `get_edge_feedback_weights`): its weight moves from
/// there instead of the edge being pruned as missing. Runs on `MockGraphDB`,
/// i.e. the trait's default lookup.
#[tokio::test]
async fn an_edge_without_a_weight_moves_from_half() {
    let rows = Rows::new();
    let graph = MockGraphDB::new();
    for id in ["src", "tgt"] {
        add_node_with_weight(&graph, id, 0.5).await;
    }
    graph
        .add_edge(
            "src",
            "tgt",
            "rel",
            Some(HashMap::from([(
                Cow::Borrowed("edge_object_id"),
                json!(edge_id()),
            )])),
        )
        .await
        .unwrap();
    let qa = rows.qa(&[], &[edge_id()]).await;
    rows.rate(&qa, 5).await;

    let result = rows.run(&graph, 0.1).await;

    assert_eq!((result.processed, result.applied), (1, 1));
    approx(edge_weight_in(&graph, &edge_id()).await, 0.55);
}

/// `edge_object_id`'s weight as `graph` reads it.
async fn edge_weight_in(graph: &dyn GraphDBTrait, edge_object_id: &str) -> f64 {
    graph
        .get_edge_feedback_weights(&[edge_object_id.to_string()])
        .await
        .unwrap()[edge_object_id]
}

/// Answers extraction with Alice `works_at` Acme.
struct AliceLlm;

#[async_trait]
impl cognee_llm::Llm for AliceLlm {
    async fn generate(
        &self,
        _messages: Vec<cognee_llm::Message>,
        _options: Option<cognee_llm::GenerationOptions>,
    ) -> cognee_llm::LlmResult<cognee_llm::GenerationResponse> {
        unreachable!("the cognify pipeline only uses structured output")
    }

    async fn create_structured_output_with_messages_raw(
        &self,
        _messages: Vec<cognee_llm::Message>,
        _json_schema: &Value,
        _options: Option<cognee_llm::GenerationOptions>,
    ) -> cognee_llm::LlmResult<Value> {
        Ok(json!({
            "nodes": [
                {"id": "alice", "name": "Alice", "type": "Person", "description": "A person."},
                {"id": "acme", "name": "Acme", "type": "Organization", "description": "A company."}
            ],
            "edges": [{
                "source_node_id": "alice",
                "target_node_id": "acme",
                "relationship_name": "works_at",
                "description": "Alice works at Acme."
            }]
        }))
    }

    fn model(&self) -> std::borrow::Cow<'_, str> {
        std::borrow::Cow::from("alice")
    }
}

/// Cognify one document about Alice into `graph`, offline, and return the
/// stored edges.
async fn cognified(graph: Arc<dyn GraphDBTrait>) -> Vec<EdgeData> {
    use cognee_database::ops::data::create_data;
    use cognee_database::ops::datasets::{attach_data_to_dataset, create_dataset};
    use cognee_storage::{MockStorage, StorageTrait};

    let (dataset_id, owner_id, data_id) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    let conn = cognee_database::connect("sqlite::memory:").await.unwrap();
    cognee_database::initialize(&conn).await.unwrap();
    create_dataset(
        &conn,
        cognee_models::Dataset::new("feedback".into(), owner_id, None, dataset_id),
    )
    .await
    .unwrap();
    let db = Arc::new(conn);
    let storage: Arc<dyn StorageTrait> = Arc::new(MockStorage::new());
    let location = storage
        .store(b"Alice works at Acme.", "alice.txt")
        .await
        .unwrap();
    let item = cognee_models::Data::builder(
        data_id,
        "alice.txt",
        location,
        "alice.txt",
        "txt",
        "text/plain",
        format!("hash-{data_id}"),
        owner_id,
    )
    .build();
    create_data(&db, item.clone()).await.unwrap();
    attach_data_to_dataset(&db, dataset_id, data_id)
        .await
        .unwrap();

    cognee_cognify::cognify(
        vec![item],
        dataset_id,
        Some(owner_id),
        None,
        None,
        Arc::new(AliceLlm),
        storage,
        Arc::clone(&graph),
        Arc::new(cognee_vector::MockVectorDB::new()),
        Arc::new(cognee_embedding::MockEmbeddingEngine::new(8)),
        Arc::clone(&db) as Arc<dyn cognee_database::RelationalDb>,
        Arc::new(cognee_database::SeaOrmPipelineRunRepository::new(
            Arc::clone(&db),
        )),
        Arc::new(cognee_core::RayonThreadPool::with_default_threads().unwrap()),
        Arc::new(cognee_ontology::NoOpOntologyResolver::new()),
        &cognee_cognify::CognifyConfig::default()
            .with_chunk_size(1500)
            .with_summarization(false),
    )
    .await
    .expect("cognify succeeds");
    graph.get_graph_data().await.unwrap().1
}

/// The `edge_object_id` cognify stored on the edge named `relationship`.
fn stored_object_id(edges: &[EdgeData], relationship: &str) -> String {
    let (source, target, _, properties) = edges
        .iter()
        .find(|(_, _, name, _)| name == relationship)
        .unwrap_or_else(|| panic!("a {relationship} edge in {edges:?}"));
    let id = properties["edge_object_id"].as_str().unwrap().to_string();
    assert_eq!(
        id,
        generate_edge_object_id(source, target, relationship).to_string()
    );
    assert_eq!(properties["feedback_weight"], json!(0.5));
    id
}

/// The SDK-1476 acceptance case on one graph backend: cognify, then an
/// answer that used the `works_at` edge rated explicitly and one that used a
/// chunk's `contains` edge rated implicitly; improve moves the first by
/// alpha and the second by half alpha.
async fn rated_answers_move_cognified_edges(graph: Arc<dyn GraphDBTrait>) {
    let edges = cognified(Arc::clone(&graph)).await;
    let works_at = stored_object_id(&edges, "works_at");
    let contains = stored_object_id(&edges, "contains");

    let rows = Rows::new();
    let explicit = rows.qa(&[], std::slice::from_ref(&works_at)).await;
    rows.rate(&explicit, 5).await;
    let implicit = rows.qa(&[], std::slice::from_ref(&contains)).await;
    rows.implicit_rating(&implicit, 5).await;

    let result = rows.run(graph.as_ref(), 0.1).await;

    assert_eq!((result.processed, result.applied), (2, 2), "{result:?}");
    // 0.5 + 0.1 * (1 - 0.5), then 0.5 + 0.05 * (1 - 0.5).
    approx(edge_weight_in(graph.as_ref(), &works_at).await, 0.55);
    approx(edge_weight_in(graph.as_ref(), &contains).await, 0.525);
    assert_eq!(
        rows.meta(&explicit).await[FEEDBACK_WEIGHTS_APPLIED_EDGE_IDS_KEY],
        json!([works_at])
    );
    assert_eq!(
        rows.meta(&implicit).await[FEEDBACK_WEIGHTS_APPLIED_SOURCE_KEY],
        json!("implicit")
    );
    // The weight sits on the stored edge, next to its other properties.
    let (_, after) = graph.get_graph_data().await.unwrap();
    let (_, _, _, properties) = after
        .iter()
        .find(|(_, _, name, _)| name == "works_at")
        .unwrap();
    approx(properties["feedback_weight"].as_f64().unwrap(), 0.55);
    assert_eq!(properties["edge_object_id"], json!(works_at));
}

#[tokio::test]
async fn rated_answers_move_cognified_edges_on_the_mock() {
    rated_answers_move_cognified_edges(Arc::new(MockGraphDB::new())).await;
}

async fn ladybug(dir: &tempfile::TempDir) -> Arc<dyn GraphDBTrait> {
    let graph: Arc<dyn GraphDBTrait> = Arc::new(
        cognee_graph::LadybugAdapter::new(&dir.path().join("graph").to_string_lossy())
            .await
            .unwrap(),
    );
    graph.initialize().await.unwrap();
    graph
}

#[tokio::test]
async fn rated_answers_move_cognified_edges_on_ladybug() {
    let dir = tempfile::tempdir().unwrap();
    rated_answers_move_cognified_edges(ladybug(&dir).await).await;
}

/// An edge written before cognify stamped Python's defaults has no
/// `edge_object_id` and no `feedback_weight`. A retriever records the id its
/// triple generates; improve finds the edge by it, moves its weight from 0.5
/// and stores the id on the edge.
#[tokio::test]
async fn an_edge_written_before_the_stamp_is_found_on_ladybug() {
    let dir = tempfile::tempdir().unwrap();
    let graph = ladybug(&dir).await;
    for id in ["alice", "acme"] {
        graph
            .add_node_raw(json!({"id": id, "name": id, "type": "Entity"}))
            .await
            .unwrap();
    }
    // What a cognify of that era stored on an extracted edge.
    graph
        .add_edge(
            "alice",
            "acme",
            "works_at",
            Some(HashMap::from([
                (Cow::Borrowed("relationship_name"), json!("works_at")),
                (Cow::Borrowed("source_node_id"), json!("alice")),
                (Cow::Borrowed("target_node_id"), json!("acme")),
                (Cow::Borrowed("ontology_valid"), json!("false")),
                (Cow::Borrowed("edge_text"), json!("Alice works at Acme.")),
            ])),
        )
        .await
        .unwrap();
    let id = generate_edge_object_id("alice", "acme", "works_at").to_string();

    let rows = Rows::new();
    let qa = rows.qa(&[], std::slice::from_ref(&id)).await;
    rows.implicit_rating(&qa, 1).await;
    let result = rows.run(graph.as_ref(), 0.1).await;

    assert_eq!((result.processed, result.applied), (1, 1), "{result:?}");
    // 0.5 + 0.05 * (0 - 0.5).
    approx(edge_weight_in(graph.as_ref(), &id).await, 0.475);
    let edges = graph.get_edges("alice").await.unwrap();
    let (_, _, _, properties) = edges.first().unwrap();
    assert_eq!(properties["edge_object_id"], json!(id));
    assert_eq!(properties["edge_text"], json!("Alice works at Acme."));
}

/// A run resolves its rows' edge ids with one lookup (SDK-1046 review F2):
/// the read of the edges that store no `edge_object_id` — on `MockGraphDB`,
/// the trait default's `get_graph_data` scan — happens once however many
/// rows address unstamped edges or ids no edge has, and the setter does not
/// look them up again. Each row still reads the weight an earlier row moved.
#[tokio::test]
async fn a_run_looks_its_edge_ids_up_once() {
    let rows = Rows::new();
    let graph = MockGraphDB::new();
    add_node_with_weight(&graph, "src", 0.5).await;
    add_node_with_weight(&graph, "tgt", 0.5).await;
    // Two edges written before cognify stamped `edge_object_id`.
    graph
        .add_edge("src", "tgt", "rel", Some(HashMap::new()))
        .await
        .unwrap();
    graph
        .add_edge("tgt", "src", "rel2", Some(HashMap::new()))
        .await
        .unwrap();
    let first = generate_edge_object_id("src", "tgt", "rel").to_string();
    let second = generate_edge_object_id("tgt", "src", "rel2").to_string();
    let ghost = generate_edge_object_id("src", "tgt", "never_stored").to_string();

    for edge_ids in [
        vec![first.clone()],
        vec![first.clone(), second.clone()],
        vec![ghost.clone()],
    ] {
        let qa = rows.qa(&[], &edge_ids).await;
        rows.rate(&qa, 5).await;
    }

    let result = rows.run(&graph, 0.1).await;

    let lookups = graph
        .get_call_log()
        .iter()
        .filter(|call| *call == "get_graph_data")
        .count();
    assert_eq!(lookups, 1, "one edge lookup for the whole run");
    assert_eq!((result.processed, result.applied), (3, 2));
    assert_eq!(result.elements_moved, 3);
    assert_eq!(result.elements_pruned, 1);

    let weight = |edges: &[EdgeData], relationship: &str| {
        let edge = edges
            .iter()
            .find(|edge| edge.2 == relationship)
            .expect("edge present");
        (
            edge.3["feedback_weight"].as_f64().unwrap(),
            edge.3["edge_object_id"].clone(),
        )
    };
    let edges = graph.get_edges("src").await.unwrap();
    // 0.5 -> 0.55 (first row) -> 0.595 (second row reads the moved weight).
    let (w, id) = weight(&edges, "rel");
    approx(w, 0.595);
    assert_eq!(id, json!(first), "the first write stored the id");
    let (w, id) = weight(&edges, "rel2");
    approx(w, 0.55);
    assert_eq!(id, json!(second));
}
