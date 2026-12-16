#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code — panics are acceptable failures"
)]
//! An entity with more relations than [`HUB_RELATIONS`] is read only toward
//! the nodes nearest the question; every other entity is read whole, as
//! before. Port of Python's `test_hub_reads.py` (SDK-1819), minus its cases
//! for stores that join the graph to the vectors (a unified engine with
//! `HYBRID_SEARCH`), which Rust does not have.

use std::borrow::Cow;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use cognee_graph::{GraphDBError, GraphDBResult, MockGraphDB, NodeData};
use cognee_llm::{GenerationOptions, Llm, Message};
use cognee_vector::{MockVectorDB, SearchResult, VectorDBResult, VectorPoint};
use serde_json::json;

use super::*;
use crate::retrievers::hybrid::HybridRetriever;
use crate::types::SearchParams;

const HUB: &str = "00000000-0000-4000-8000-000000000001";
const NEAR: &str = "00000000-0000-4000-8000-000000000002";
const FAR: &str = "00000000-0000-4000-8000-000000000003";
const KIND: &str = "00000000-0000-4000-8000-000000000004";

const NEAR_TEXT: &str = "Near works with Hub.";
/// Carries every word of the question, but its far end is not among the
/// nearest nodes.
const FAR_TEXT: &str = "Who works with Hub?";
const QUERY: &str = "Who works with Hub?";

/// The scored collections, as Python's `sorted(set(NODE_VECTOR_COLLECTIONS.values()))`.
fn scored_collections() -> Vec<String> {
    let mut names: Vec<String> = NODE_VECTOR_COLLECTIONS
        .iter()
        .map(|(_, (data_type, field))| format!("{data_type}_{field}"))
        .collect();
    names.sort();
    names.dedup();
    names
}

/// A graph call `build_entities` made: the method and its id arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
enum GraphCall {
    CountRelations(Vec<String>, usize),
    Neighborhood(Vec<String>, usize),
    NeighborhoodByEdgeTypes(Vec<String>, Vec<String>),
    EdgesBetween(Vec<String>, Vec<String>),
}

/// A `MockGraphDB` that records the reads `build_entities` makes of it, and
/// can fail `get_edges_between`.
struct RecordingGraph {
    inner: MockGraphDB,
    calls: Mutex<Vec<GraphCall>>,
    fail_edges_between: bool,
}

impl RecordingGraph {
    fn new(inner: MockGraphDB) -> Self {
        Self {
            inner,
            calls: Mutex::new(Vec::new()),
            fail_edges_between: false,
        }
    }

    fn calls(&self) -> Vec<GraphCall> {
        self.calls.lock().unwrap().clone() // lock poison is unrecoverable
    }

    fn record(&self, call: GraphCall) {
        self.calls.lock().unwrap().push(call); // lock poison is unrecoverable
    }

    fn edges_between_calls(&self) -> Vec<(Vec<String>, Vec<String>)> {
        self.calls()
            .into_iter()
            .filter_map(|call| match call {
                GraphCall::EdgesBetween(first, second) => Some((first, second)),
                _ => None,
            })
            .collect()
    }
}

#[async_trait]
impl GraphDBTrait for RecordingGraph {
    async fn count_relations(
        &self,
        node_ids: &[String],
        at_most: usize,
    ) -> GraphDBResult<HashMap<String, usize>> {
        self.record(GraphCall::CountRelations(node_ids.to_vec(), at_most));
        self.inner.count_relations(node_ids, at_most).await
    }
    async fn get_neighborhood(
        &self,
        node_ids: &[String],
        depth: usize,
    ) -> GraphDBResult<(Vec<GraphNode>, Vec<EdgeData>)> {
        self.record(GraphCall::Neighborhood(node_ids.to_vec(), depth));
        self.inner.get_neighborhood(node_ids, depth).await
    }
    async fn get_neighborhood_by_edge_types(
        &self,
        node_ids: &[String],
        edge_types: &[String],
    ) -> GraphDBResult<(Vec<GraphNode>, Vec<EdgeData>)> {
        self.record(GraphCall::NeighborhoodByEdgeTypes(
            node_ids.to_vec(),
            edge_types.to_vec(),
        ));
        self.inner
            .get_neighborhood_by_edge_types(node_ids, edge_types)
            .await
    }
    async fn get_edges_between(
        &self,
        node_ids: &[String],
        other_ids: &[String],
    ) -> GraphDBResult<(Vec<GraphNode>, Vec<EdgeData>)> {
        self.record(GraphCall::EdgesBetween(
            node_ids.to_vec(),
            other_ids.to_vec(),
        ));
        if self.fail_edges_between {
            return Err(GraphDBError::QueryError("statement timeout".into()));
        }
        self.inner.get_edges_between(node_ids, other_ids).await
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
    async fn get_filtered_graph_data(
        &self,
        filters: &HashMap<Cow<'static, str>, Vec<Value>>,
    ) -> GraphDBResult<(Vec<GraphNode>, Vec<EdgeData>)> {
        self.inner.get_filtered_graph_data(filters).await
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
}

/// A vector search `build_entities` made: the collection, the limit, the
/// node set and its operator.
#[derive(Debug, Clone, PartialEq, Eq)]
struct VectorSearch {
    collection: String,
    limit: usize,
    node_name: Option<Vec<String>>,
    operator: Option<String>,
}

/// A `MockVectorDB` that records its searches.
struct RecordingVectors {
    inner: MockVectorDB,
    searches: Mutex<Vec<VectorSearch>>,
}

impl RecordingVectors {
    fn searches(&self) -> Vec<VectorSearch> {
        self.searches.lock().unwrap().clone() // lock poison is unrecoverable
    }

    fn record(&self, search: VectorSearch) {
        self.searches.lock().unwrap().push(search); // lock poison is unrecoverable
    }
}

#[async_trait]
impl VectorDB for RecordingVectors {
    async fn create_collection(
        &self,
        data_type: &str,
        field_name: &str,
        dimension: usize,
    ) -> VectorDBResult<()> {
        self.inner
            .create_collection(data_type, field_name, dimension)
            .await
    }
    async fn has_collection(&self, data_type: &str, field_name: &str) -> VectorDBResult<bool> {
        self.inner.has_collection(data_type, field_name).await
    }
    async fn index_points(
        &self,
        data_type: &str,
        field_name: &str,
        points: &[VectorPoint],
    ) -> VectorDBResult<()> {
        self.inner.index_points(data_type, field_name, points).await
    }
    async fn search_similar(
        &self,
        data_type: &str,
        field_name: &str,
        query_vector: &[f32],
        top_k: usize,
    ) -> VectorDBResult<Vec<SearchResult>> {
        self.record(VectorSearch {
            collection: format!("{data_type}_{field_name}"),
            limit: top_k,
            node_name: None,
            operator: None,
        });
        self.inner
            .search_similar(data_type, field_name, query_vector, top_k)
            .await
    }
    async fn search_similar_filtered(
        &self,
        data_type: &str,
        field_name: &str,
        query_vector: &[f32],
        top_k: usize,
        node_name: Option<&[String]>,
        node_name_filter_operator: &str,
    ) -> VectorDBResult<Vec<SearchResult>> {
        self.record(VectorSearch {
            collection: format!("{data_type}_{field_name}"),
            limit: top_k,
            node_name: node_name.map(<[String]>::to_vec),
            operator: Some(node_name_filter_operator.to_string()),
        });
        self.inner
            .search_similar_filtered(
                data_type,
                field_name,
                query_vector,
                top_k,
                node_name,
                node_name_filter_operator,
            )
            .await
    }
    async fn delete_collection(&self, data_type: &str, field_name: &str) -> VectorDBResult<()> {
        self.inner.delete_collection(data_type, field_name).await
    }
    async fn retrieve(
        &self,
        data_type: &str,
        field_name: &str,
        ids: &[Uuid],
    ) -> VectorDBResult<Vec<SearchResult>> {
        self.inner.retrieve(data_type, field_name, ids).await
    }
    async fn score_by_ids(
        &self,
        data_type: &str,
        field_name: &str,
        ids: &[Uuid],
        query_vector: &[f32],
    ) -> VectorDBResult<Option<Vec<SearchResult>>> {
        self.inner
            .score_by_ids(data_type, field_name, ids, query_vector)
            .await
    }
    async fn collection_size(&self, data_type: &str, field_name: &str) -> VectorDBResult<usize> {
        self.inner.collection_size(data_type, field_name).await
    }
}

/// Every scored collection, empty but `Entity_name`, which holds `rows`
/// (id, similarity to the query vector `[1, 0]`, `belongs_to_set`).
async fn vectors(rows: &[(&str, f32, Option<&str>)]) -> RecordingVectors {
    let inner = MockVectorDB::new();
    for (_, (data_type, field)) in NODE_VECTOR_COLLECTIONS {
        if !inner.has_collection(data_type, field).await.unwrap() {
            inner.create_collection(data_type, field, 2).await.unwrap();
        }
    }
    for &(id, similarity, node_set) in rows {
        let vector = vec![similarity, (1.0 - similarity * similarity).max(0.0).sqrt()];
        let mut point =
            VectorPoint::new(Uuid::parse_str(id).unwrap(), vector).with_metadata("id", json!(id));
        if let Some(node_set) = node_set {
            point = point.with_metadata("belongs_to_set", json!([node_set]));
        }
        inner
            .index_points("Entity", "name", &[point])
            .await
            .unwrap();
    }
    RecordingVectors {
        inner,
        searches: Mutex::new(Vec::new()),
    }
}

/// The hub with `relations` relations: an `is_a` edge to `company`, a
/// relation to `Near` and one to `Far` (whose text carries the question's
/// words), and fillers to make up the count. `node_sets` gives the node set
/// of the hub, `Near` and `Far`.
async fn hub_graph(relations: usize, node_sets: Option<[&str; 3]>) -> MockGraphDB {
    assert!(relations >= 3);
    let graph = MockGraphDB::new();
    let node = |id: &str, name: &str, node_type: &str, node_set: Option<&str>| {
        let mut node = json!({"id": id, "name": name, "type": node_type});
        if let Some(node_set) = node_set {
            node["belongs_to_set"] = json!([node_set]);
        }
        node
    };
    let sets = node_sets.map(|sets| sets.map(Some)).unwrap_or([None; 3]);
    let mut nodes = vec![
        node(HUB, "Hub", "Entity", sets[0]),
        node(NEAR, "Near", "Entity", sets[1]),
        node(FAR, "Far", "Entity", sets[2]),
        node(KIND, "company", "EntityType", None),
    ];
    let text = |value: &str| HashMap::from([(Cow::Borrowed("edge_text"), json!(value))]);
    let mut edges: Vec<EdgeData> = vec![
        (HUB.into(), KIND.into(), "is_a".into(), HashMap::new()),
        (
            NEAR.into(),
            HUB.into(),
            "works_with".into(),
            text(NEAR_TEXT),
        ),
        (FAR.into(), HUB.into(), "works_with".into(), text(FAR_TEXT)),
    ];
    for index in 0..relations - 3 {
        let id = format!("10000000-0000-4000-8000-{index:012}");
        nodes.push(node(&id, &format!("Filler {index}"), "Entity", None));
        edges.push((id, HUB.into(), "knows".into(), HashMap::new()));
    }
    graph.add_nodes_raw(nodes).await.unwrap();
    graph.add_edges(&edges).await.unwrap();
    graph
}

/// An entity hit at cosine `similarity` to the query, carried as the vector
/// distance `1 - similarity` a search reports.
fn hit(id: &str, name: &str, similarity: f32) -> SearchItem {
    SearchItem {
        id: Uuid::parse_str(id).ok(),
        score: Some(1.0 - similarity),
        payload: json!({"id": id, "name": name, "type": "Entity"}),
    }
}

async fn build_with(
    graph: &dyn GraphDBTrait,
    vector_db: &dyn VectorDB,
    hits: &[SearchItem],
    node_name: Option<&[String]>,
    operator: &str,
    facts_reach: Option<usize>,
) -> (Vec<EntityResult>, Vec<SearchItem>) {
    let ranking = EdgeRankingQuery {
        vector_db,
        query: QUERY,
        query_vector: &[1.0, 0.0],
        facts_reach,
    };
    build_entities(graph, hits, 10_000, node_name, operator, &ranking).await
}

async fn build_hub(
    graph: &dyn GraphDBTrait,
    vector_db: &dyn VectorDB,
) -> (Vec<EntityResult>, Vec<SearchItem>) {
    let hits = [hit(HUB, "Hub", 0.8)];
    build_with(graph, vector_db, &hits, None, "OR", None).await
}

fn bullet_texts(entity: &EntityResult) -> Vec<&str> {
    entity.edges.iter().map(|edge| edge.text.as_str()).collect()
}

#[test]
fn a_hub_is_read_to_twice_what_the_search_can_show_and_never_fewer_than_the_floor() {
    let cases = [
        (None, HUB_NEAREST_NODES_FLOOR),
        // The retriever's defaults: 5 + 5 x 10.
        (Some(55), HUB_NEAREST_NODES_FLOOR),
        (Some(HUB_NEAREST_NODES_FLOOR / 2), HUB_NEAREST_NODES_FLOOR),
        (
            Some(HUB_NEAREST_NODES_FLOOR / 2 + 1),
            HUB_NEAREST_NODES_FLOOR + 2,
        ),
        (Some(1_000), 2_000),
    ];
    for (reach, nearest) in cases {
        assert_eq!(hub_nearest_nodes(reach), nearest, "{reach:?}");
    }
}

/// Python `test_the_retriever_reads_a_hub_to_twice_the_answer_it_can_show`:
/// the retriever's reach is the fact budget plus every edge the shown
/// entities can list.
#[test]
fn the_retriever_reads_a_hub_to_twice_the_answer_it_can_show() {
    // (facts_top_k, entities_top_k, max_edges_per_entity) -> nearest nodes.
    let cases = [
        ((5, 5, 10), HUB_NEAREST_NODES_FLOOR),
        ((30, 40, 20), 2 * 830),
        ((500, 5, 10), 2 * 550),
    ];
    for ((facts, entities, edges), nearest) in cases {
        let reach = facts_reach(facts, entities, edges);
        assert_eq!(hub_nearest_nodes(Some(reach)), nearest);
    }
}

/// An `Llm` the entity lane never calls.
struct UnusedLlm;

#[async_trait]
impl Llm for UnusedLlm {
    async fn generate(
        &self,
        _messages: Vec<Message>,
        _options: Option<GenerationOptions>,
    ) -> cognee_llm::LlmResult<cognee_llm::GenerationResponse> {
        unreachable!("the entity lane does not generate")
    }

    async fn create_structured_output_with_messages_raw(
        &self,
        _messages: Vec<Message>,
        _json_schema: &Value,
        _options: Option<GenerationOptions>,
    ) -> cognee_llm::LlmResult<Value> {
        unreachable!("the entity lane does not generate")
    }

    fn model(&self) -> std::borrow::Cow<'_, str> {
        std::borrow::Cow::from("unused")
    }
}

/// Python `test_the_retriever_reads_a_hub_to_twice_the_answer_it_can_show`,
/// through the retriever: its own `facts_top_k`, `entities_top_k` and
/// `max_edges_per_entity` set the limit of every nearest-node search a hub
/// entity makes.
#[tokio::test]
async fn the_retriever_passes_its_settings_to_a_hub_read() {
    // (facts_top_k, entities_top_k, max_edges_per_entity) -> nearest nodes;
    // `None` is the retriever's defaults.
    let cases = [
        (None, HUB_NEAREST_NODES_FLOOR),
        (Some((30, 40, 20)), 2 * 830),
        (Some((500, 5, 10)), 2 * 550),
    ];
    for (settings, nearest) in cases {
        let graph = Arc::new(RecordingGraph::new(
            hub_graph(HUB_RELATIONS + 1, None).await,
        ));
        let vector_db = Arc::new(vectors(&[(HUB, 0.8, None), (NEAR, 0.5, None)]).await);
        let retriever = HybridRetriever::new(
            Arc::clone(&vector_db) as Arc<dyn VectorDB>,
            Arc::new(cognee_embedding::MockEmbeddingEngine::new(2)),
            Arc::clone(&graph) as Arc<dyn GraphDBTrait>,
            Arc::new(UnusedLlm),
            None,
            settings.map(|(_, entities, _)| entities),
            settings.map(|(facts, _, _)| facts),
            settings.map(|(_, _, edges)| edges),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        );
        let lanes = retriever.resolve_lanes(&SearchParams::default());

        retriever
            .retrieve_entities_and_facts(
                QUERY,
                &[1.0, 0.0],
                lanes.entities_top_k,
                lanes.facts_top_k,
                lanes.max_edges_per_entity,
                None,
                &lanes.node_name_filter_operator,
                false,
            )
            .await
            .unwrap();

        assert!(
            graph.calls().contains(&GraphCall::NeighborhoodByEdgeTypes(
                vec![HUB.to_string()],
                vec!["is_a".to_string()],
            )),
            "{settings:?}: the hub was not read as a hub"
        );
        // The first search finds the entities; every later one is the hub's.
        let searches = vector_db.searches();
        assert_eq!(searches[0].collection, "Entity_name", "{settings:?}");
        assert_eq!(searches[0].limit, lanes.entities_top_k, "{settings:?}");
        let hub_searches = &searches[1..];
        assert_eq!(
            hub_searches.len(),
            scored_collections().len(),
            "{settings:?}"
        );
        assert!(
            hub_searches.iter().all(|search| search.limit == nearest),
            "{settings:?}: {hub_searches:?}"
        );
    }
}

#[tokio::test]
async fn an_entity_at_the_threshold_is_read_whole() {
    let graph = RecordingGraph::new(hub_graph(HUB_RELATIONS, None).await);
    let vector_db = vectors(&[(NEAR, 0.9, None)]).await;

    let (entities, _) = build_hub(&graph, &vector_db).await;

    assert_eq!(
        graph.calls(),
        vec![
            GraphCall::CountRelations(vec![HUB.to_string()], HUB_RELATIONS + 1),
            GraphCall::Neighborhood(vec![HUB.to_string()], 1),
        ]
    );
    assert!(vector_db.searches().is_empty());
    let texts = bullet_texts(&entities[0]);
    assert!(texts.contains(&NEAR_TEXT) && texts.contains(&FAR_TEXT));
    assert_eq!(texts.len(), HUB_RELATIONS);
}

/// The hybrid case with a hub entity: 1,001 relations, of which it shows its
/// type and its relation to the one node near the question.
#[tokio::test]
async fn a_hub_shows_its_type_and_its_relations_to_the_nearest_nodes_only() {
    let graph = RecordingGraph::new(hub_graph(HUB_RELATIONS + 1, None).await);
    let vector_db = vectors(&[(NEAR, 0.9, None)]).await;

    let (entities, facts) = build_hub(&graph, &vector_db).await;

    let calls = graph.calls();
    // Its whole neighbourhood is never read; its type edges are.
    assert!(
        !calls
            .iter()
            .any(|call| matches!(call, GraphCall::Neighborhood(..))),
        "{calls:?}"
    );
    assert!(calls.contains(&GraphCall::NeighborhoodByEdgeTypes(
        vec![HUB.to_string()],
        vec!["is_a".to_string()],
    )));
    let between = graph.edges_between_calls();
    assert_eq!(between[0], (vec![HUB.to_string()], vec![NEAR.to_string()]));
    // The neighbour it reached, read for the edges between neighbours.
    assert_eq!(between[1], (vec![NEAR.to_string()], vec![NEAR.to_string()]));
    assert_eq!(
        bullet_texts(&entities[0]),
        vec!["Hub is a company.", NEAR_TEXT]
    );
    let fact_texts: Vec<&str> = facts
        .iter()
        .filter_map(|fact| fact.payload.get("text").and_then(Value::as_str))
        .collect();
    assert!(!fact_texts.contains(&FAR_TEXT), "{fact_texts:?}");
}

/// Nodes of other node sets can be nearer the question than the hub's only
/// neighbour in the wanted one. They are dropped after the read, so they must
/// not take its place among the nearest.
#[tokio::test]
async fn a_scoped_search_reads_a_hub_toward_the_nearest_nodes_of_its_node_set() {
    let graph = RecordingGraph::new(
        hub_graph(HUB_RELATIONS + 1, Some(["wanted", "wanted", "other"])).await,
    );
    let vector_db = vectors(&[(NEAR, 0.5, Some("wanted")), (FAR, 0.99, Some("other"))]).await;
    let wanted = vec!["wanted".to_string()];

    let hits = [hit(HUB, "Hub", 0.8)];
    let (entities, _) = build_with(&graph, &vector_db, &hits, Some(&wanted), "AND", None).await;

    let searches = vector_db.searches();
    assert_eq!(searches.len(), scored_collections().len());
    assert!(searches.iter().all(|search| {
        search.node_name.as_deref() == Some(wanted.as_slice())
            && search.operator.as_deref() == Some("AND")
    }));
    assert_eq!(
        graph.edges_between_calls()[0],
        (vec![HUB.to_string()], vec![NEAR.to_string()])
    );
    assert!(bullet_texts(&entities[0]).contains(&NEAR_TEXT));
}

#[tokio::test]
async fn an_unscoped_search_reads_a_hub_toward_the_nearest_nodes_of_every_node_set() {
    let graph = RecordingGraph::new(hub_graph(HUB_RELATIONS + 1, None).await);
    let vector_db = vectors(&[(NEAR, 0.9, None)]).await;

    build_hub(&graph, &vector_db).await;

    let searches = vector_db.searches();
    assert!(!searches.is_empty());
    assert!(searches.iter().all(|search| search.node_name.is_none()));
}

#[tokio::test]
async fn the_nearest_nodes_are_asked_for_once_per_scored_collection() {
    for (reach, nearest) in [
        (None, HUB_NEAREST_NODES_FLOOR),
        (Some(55), HUB_NEAREST_NODES_FLOOR),
        (Some(600), 1_200),
    ] {
        let graph = RecordingGraph::new(hub_graph(HUB_RELATIONS + 1, None).await);
        let vector_db = vectors(&[(NEAR, 0.9, None)]).await;

        let hits = [hit(HUB, "Hub", 0.8)];
        build_with(&graph, &vector_db, &hits, None, "OR", reach).await;

        let searches = vector_db.searches();
        let mut collections: Vec<String> = searches
            .iter()
            .map(|search| search.collection.clone())
            .collect();
        collections.sort();
        assert_eq!(collections, scored_collections(), "{reach:?}");
        assert!(
            searches.iter().all(|search| search.limit == nearest),
            "{reach:?}: {searches:?}"
        );
    }
}

/// Python `test_a_hub_among_another_hub_s_neighbours_is_not_read_as_a_neighbour`,
/// on the index read: a hub near the question is not one of the nearest
/// nodes its relations are read to.
#[tokio::test]
async fn a_hub_among_the_nearest_nodes_is_not_read_as_a_neighbour() {
    let graph = RecordingGraph::new(hub_graph(HUB_RELATIONS + 1, None).await);
    let vector_db = vectors(&[(HUB, 0.95, None), (NEAR, 0.9, None)]).await;

    build_hub(&graph, &vector_db).await;

    assert_eq!(
        graph.edges_between_calls()[0],
        (vec![HUB.to_string()], vec![NEAR.to_string()])
    );
}

/// A hub's bounded read and a neighbour's whole one return the same edge: it
/// is one connection, listed under both entities and once among the facts.
#[tokio::test]
async fn an_edge_a_hub_and_a_neighbour_both_read_is_one_connection() {
    let graph = RecordingGraph::new(hub_graph(HUB_RELATIONS + 1, None).await);
    let vector_db = vectors(&[(NEAR, 0.9, None)]).await;

    let hits = [hit(HUB, "Hub", 0.8), hit(NEAR, "Near", 0.9)];
    let (entities, facts) = build_with(&graph, &vector_db, &hits, None, "OR", None).await;

    let calls = graph.calls();
    assert_eq!(
        calls[0],
        GraphCall::CountRelations(vec![HUB.to_string(), NEAR.to_string()], HUB_RELATIONS + 1)
    );
    assert!(calls.contains(&GraphCall::Neighborhood(vec![NEAR.to_string()], 1)));
    assert!(bullet_texts(&entities[0]).contains(&NEAR_TEXT));
    assert!(bullet_texts(&entities[1]).contains(&NEAR_TEXT));
    let shared = facts
        .iter()
        .filter(|fact| fact.payload.get("text").and_then(Value::as_str) == Some(NEAR_TEXT))
        .count();
    assert_eq!(shared, 1, "{facts:?}");
}

/// A failed hub read is a failed neighbourhood read: the entity is shown
/// without relations (Python `test_a_failed_joint_read_is_not_replaced_by_the_other_read`).
#[tokio::test]
async fn a_failed_hub_read_shows_the_entity_without_relations() {
    let mut graph = RecordingGraph::new(hub_graph(HUB_RELATIONS + 1, None).await);
    graph.fail_edges_between = true;
    let vector_db = vectors(&[(NEAR, 0.9, None)]).await;

    let (entities, facts) = build_hub(&graph, &vector_db).await;

    assert_eq!(
        entities.iter().map(|e| e.id.as_str()).collect::<Vec<_>>(),
        vec![HUB]
    );
    assert!(entities[0].edges.is_empty());
    assert!(facts.is_empty());
}

#[test]
fn deduplicated_edges_keep_the_first_place_and_the_last_properties() {
    let edge = |s: &str, t: &str, value: i64| -> EdgeData {
        (
            s.into(),
            t.into(),
            "r".into(),
            HashMap::from([(Cow::Borrowed("v"), json!(value))]),
        )
    };
    let unique = deduplicated_edges(vec![
        edge("a", "b", 1),
        edge("c", "d", 2),
        edge("a", "b", 3),
    ]);
    assert_eq!(unique, vec![edge("a", "b", 3), edge("c", "d", 2)]);
}
