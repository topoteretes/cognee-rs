//! Entity neighborhood → edge-bullet rendering for the hybrid retriever.
//!
//! Port of `cognee/modules/retrieval/hybrid/entities.py`. Turns already-fetched
//! `Entity_name` vector hits plus their one-hop graph neighborhood into the
//! per-entity edge-bullet blocks the hybrid retriever renders into the LLM
//! prompt, and the related-fact candidates. Only [`build_entities`]'s graph
//! reads (the neighbourhood, and for a hub the reads [`hub_neighbourhood`]
//! makes), its vector searches for a hub's nearest nodes and its
//! `score_by_ids` calls (the neighbours' stored vectors, which rank the
//! edges) are I/O; the dedupe / sort / truncate / formatting logic is pure.
//!
//! # Known limitation — `belongs_to_set` is not inherited by entities
//!
//! Rust's `expand_with_nodes_and_edges` port constructs entities with
//! `Entity::new(&node.name, None, &node.name, Some(dataset_id))`
//! (`crates/cognify/src/graph_integration/expansion.rs:471`), which never
//! propagates the source chunk's NodeSet names into `belongs_to_set`; that
//! field only carries the dataset-UUID default from the `DataPoint` base
//! constructor (`crates/models/src/data_point.rs:135`). A dataset-UUID string
//! never matches a `node_name` filter of NodeSet names, so on this workspace a
//! `node_name`-scoped hybrid search's `Entity_name` query structurally returns
//! zero entity hits — a strictly narrower miss than Python, whose entities
//! inherit `data_chunk.belongs_to_set` and therefore survive a scoped search
//! (only facts are hidden). This is out of scope here and tracked as a
//! follow-up backfill task, not fixed in this module.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use cognee_graph::{EdgeData, EdgeKey, GraphDBTrait, GraphNode, IS_A_RELATIONSHIP};
use cognee_vector::VectorDB;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::chunks::search_collection;
use super::facts::{CONTAINS_FACT_PREFIX, EdgeLite, connection_edge_type_id};
use super::results::{
    dataset_membership, display_value, first_display_value, payload, payload_matches_node_filter,
    result_id,
};
use crate::graph_retrieval::edge_distance::{
    CONTAINS_RELATIONSHIP, edge_distance, relation_text_matches,
};
use crate::graph_retrieval::edge_object_id_of;
use crate::types::{SearchError, SearchItem};

/// A node in a rebuilt connection triple: a JSON object carrying at least an
/// `"id"` (Python's `nodes_by_id.get(id, {"id": id})` dict).
type NodeLite = Value;

/// A resolved entity plus its ranked edge bullets.
///
/// Port of the Python entity dict (`_entity_from_result`, `entities.py:165-177`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct EntityResult {
    pub id: String,
    pub name: String,
    pub description: Option<String>,
    pub entity_type: Option<String>,
    pub edges: Vec<EdgeBullet>,
    /// Dedupe ids ([`connection_edge_type_id`]) of connections the block
    /// expresses without a bullet of their own — a chunk-mention edge repeating the description line. The
    /// facts lane excludes them like the bullets' ids
    /// ([`super::facts::select_facts_for_entities`]). Rust-only.
    pub covered_edge_type_ids: Vec<String>,
    /// The datasets the entity's own vector row belongs to
    /// ([`super::results::dataset_membership`]). Rust-only: the dataset scope
    /// filter admits the entity on this membership and nothing else.
    pub dataset_ids: Vec<String>,
}

/// A single rendered edge bullet for an entity.
///
/// Port of the Python edge dict (`_edge_bullet`, `entities.py:262-281`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct EdgeBullet {
    pub text: String,
    pub source: Option<String>,
    pub target: Option<String>,
    pub source_id: Option<String>,
    pub relationship: Option<String>,
    pub target_id: Option<String>,
    /// The id of the edge's retrieval text ([`connection_edge_type_id`]):
    /// the key a fact already shown as a bullet is recognised by. No vector
    /// row carries it.
    pub edge_type_id: Option<String>,
    /// The edge's `edge_object_id`, which feedback moves its weight by: the
    /// one it stores, else the one its triple generates
    /// ([`edge_object_id_of`]). Python's bullet carries the stored one only.
    pub edge_object_id: Option<String>,
}

/// The vector collection of each node type a neighbourhood edge is scored
/// from: the types the entity and chunk lanes search. Python's
/// `NODE_VECTOR_COLLECTIONS`.
const NODE_VECTOR_COLLECTIONS: [(&str, (&str, &str)); 6] = [
    ("Entity", ("Entity", "name")),
    ("DltColumn", ("DltColumn", "properties")),
    ("SchemaTable", ("SchemaTable", "name")),
    ("SchemaRelationship", ("SchemaRelationship", "name")),
    ("DocumentChunk", ("DocumentChunk", "text")),
    (
        cognee_models::DLT_ROW_TYPE,
        (cognee_models::DLT_ROW_TYPE, "text"),
    ),
];

/// An entity with more relations than this is a hub: hybrid search does not
/// read its whole one-hop neighbourhood, whose cost grows with its relations,
/// but only its type edges and its relations to the nodes nearest the
/// question ([`hub_neighbourhood`]). Up to here a full read costs little next
/// to the rest of a search. What a hub no longer shows: a relation whose
/// other end is not among those nearest nodes, also when the relation's own
/// text carries the question's words. Python's `HUB_RELATIONS` (SDK-1819).
pub(crate) const HUB_RELATIONS: usize = 1_000;

/// The fewest nodes of each scored collection a hub's relations are read to
/// ([`hub_nearest_nodes`]). Python's `HUB_NEAREST_NODES_FLOOR`.
///
/// The nearest nodes of the whole dataset are taken, connected to the hub or
/// not: of each scored collection ([`NODE_VECTOR_COLLECTIONS`]), twice the
/// relation candidates the search can show, and never fewer than this floor,
/// so a hub's edge bullets and the related facts are filled from them. 1,000
/// is the most a vector search serves through its index, so a default search
/// reads that many. Python measured it on a simulated graph of 960,000 nodes
/// and 1.15 million edges (a company with 80,000 relations, roles and cities
/// with about 3,000 each), 13 questions with known answers: 321 right answers
/// in the context at 1,000, 299 at 200 and 298 at 500 or without the bound;
/// median search 1.24 s, 0.73 s, 0.86 s and 34.5 s. A node farther than these
/// is not reached from a hub; a search that asks for a larger answer reads
/// more.
pub(crate) const HUB_NEAREST_NODES_FLOOR: usize = 1_000;

/// The nodes of each scored collection a hub's relations are read to: twice
/// `facts_reach`, and never fewer than [`HUB_NEAREST_NODES_FLOOR`]. Without
/// `facts_reach` (a caller that does not say how far fact selection reaches)
/// it is the floor. Python's `hub_nearest_nodes`.
pub(crate) fn hub_nearest_nodes(facts_reach: Option<usize>) -> usize {
    match facts_reach {
        None => HUB_NEAREST_NODES_FLOOR,
        Some(reach) => reach.saturating_mul(2).max(HUB_NEAREST_NODES_FLOOR),
    }
}

/// How far down the fact candidates fact selection can reach: the fact
/// budget plus every edge the shown entities can list. What the hybrid
/// retriever passes as [`EdgeRankingQuery::facts_reach`], Python's
/// `facts_top_k + entities_top_k * max(0, max_edges_per_entity)`.
pub(crate) fn facts_reach(
    facts_top_k: usize,
    entities_top_k: usize,
    max_edges_per_entity: usize,
) -> usize {
    facts_top_k.saturating_add(entities_top_k.saturating_mul(max_edges_per_entity))
}

/// What the edges of the entities' neighbourhood are ranked against: the
/// query, its vector, and the store holding the vectors of the nodes they
/// join.
pub(crate) struct EdgeRankingQuery<'a> {
    pub vector_db: &'a dyn VectorDB,
    pub query: &'a str,
    pub query_vector: &'a [f32],
    /// How far down the fact candidates fact selection can reach: the fact
    /// budget plus every edge the shown entities can list. A hub's relations
    /// are read to twice as many nearest nodes ([`hub_nearest_nodes`]).
    /// `None` reads to the floor. Python's `facts_reach`.
    pub facts_reach: Option<usize>,
}

/// Build the entity blocks for the given `Entity_name` hits, and the related
/// fact candidates.
///
/// Port of `build_entities` (`entities.py`). Returns `([], [])` for no hits.
/// Builds one entity per hit; if no hit has a nonempty id, returns the
/// entities unedited (no neighborhood call). Otherwise fetches the one-hop
/// neighborhood, drops neighbours outside the requested node set (see
/// [`keep_scoped_connections`]) and attaches ranked edge bullets.
///
/// Edges come from the graph and are ranked by [`edge_distance`]: from the
/// vectors already stored for their endpoints ([`score_neighborhood`]) and
/// from the share of the query's words their own text carries, weighed over
/// every edge read here. Edges have no vectors of their own (SDK-1613), so no
/// `EdgeType_relationship_name` collection is searched. Within an entity, type
/// edges come first, then scored edges nearest first, then edges no stored
/// vector scores, in graph order.
///
/// The second value is the fact candidates: every edge of the neighbourhood
/// read for the hits, once, nearest first and unscored last — the entities'
/// own edges and the edges between two of their neighbours, which no entity
/// lists — as items carrying the edge's dedupe id
/// ([`connection_edge_type_id`]), its text and the dataset membership of the
/// entities it was read for. Being read from the scoped connections, they
/// need no further node-set check.
///
/// A hub (more than [`HUB_RELATIONS`] relations, found by
/// [`GraphDBTrait::count_relations`]) is read with its type edges and its
/// relations to the nodes nearest the question only ([`hub_neighbourhood`]);
/// every other hit's neighbourhood is read whole, as one read.
///
/// **Fail-open:** an error of any of those reads — the `count_relations`
/// probe, which runs on every search, a hub's nearest-node vector searches,
/// or a graph read — is logged and every entity is returned with empty edges
/// and no facts, not only the hub. The error is never propagated. This is
/// Python's behaviour: one `try` in `build_entities` wraps the hub probe, the
/// plain read and the hub read, and returns bare entities on any exception. A
/// vector store that cannot score by id, or a failed scoring call, leaves the
/// neighbours unscored rather than failing the search.
pub(crate) async fn build_entities(
    graph: &dyn GraphDBTrait,
    entity_hits: &[SearchItem],
    max_edges_per_entity: usize,
    node_name: Option<&[String]>,
    node_name_filter_operator: &str,
    ranking: &EdgeRankingQuery<'_>,
) -> (Vec<EntityResult>, Vec<SearchItem>) {
    if entity_hits.is_empty() {
        return (vec![], vec![]);
    }

    let mut entities: Vec<EntityResult> = entity_hits.iter().map(entity_from_result).collect();
    let entity_ids: Vec<String> = entities
        .iter()
        .filter(|entity| !entity.id.is_empty())
        .map(|entity| entity.id.clone())
        .collect();
    if entity_ids.is_empty() {
        return (entities, vec![]);
    }

    let read = read_neighbourhood(
        graph,
        &entity_ids,
        node_name,
        node_name_filter_operator,
        ranking,
    );
    let (nodes, edges) = match read.await {
        Ok(neighborhood) => neighborhood,
        Err(error) => {
            tracing::warn!(
                %error,
                "Graph neighborhood retrieval failed; returning entities without edges"
            );
            return (entities, vec![]);
        }
    };

    let mut neighbourhood = partition_neighborhood(&entity_ids, nodes, edges);
    keep_scoped_connections(&mut neighbourhood, node_name, node_name_filter_operator);
    let between = between_kept_neighbours(&neighbourhood);
    let distances = score_neighborhood(
        ranking.vector_db,
        entity_hits,
        &neighbourhood,
        ranking.query_vector,
    )
    .await;
    // Every edge read here, once each, in entity order then the edges between
    // neighbours: the order Python's `every_edge` walks.
    let every_edge: Vec<usize> = entity_ids
        .iter()
        .filter_map(|id| neighbourhood.by_entity.get(id))
        .flatten()
        .copied()
        .chain(between.iter().copied())
        .collect();
    let ranked = rank_edges(
        ranking.query,
        &neighbourhood.triples,
        &every_edge,
        &distances,
    );

    for entity in &mut entities {
        let connections = neighbourhood
            .by_entity
            .get(&entity.id)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        (entity.edges, entity.covered_edge_type_ids) = edge_bullets_from_connections(
            connections,
            &ranked,
            max_edges_per_entity,
            entity.description.as_deref(),
        );
    }
    let facts = fact_candidates(&every_edge, &ranked, &neighbourhood, &between, &entities);
    (entities, facts)
}

/// The neighbourhood read for the entity hits: the hubs among them
/// ([`hub_ids`]) through [`hub_neighbourhood`], every other hit's whole
/// one-hop neighbourhood as one read, the two concurrently. Python's read in
/// `build_entities`.
async fn read_neighbourhood(
    graph: &dyn GraphDBTrait,
    entity_ids: &[String],
    node_name: Option<&[String]>,
    node_name_filter_operator: &str,
    ranking: &EdgeRankingQuery<'_>,
) -> Result<(Vec<GraphNode>, Vec<EdgeData>), SearchError> {
    let hubs = hub_ids(graph, entity_ids).await?;
    let plain_ids: Vec<String> = entity_ids
        .iter()
        .filter(|id| !hubs.contains(*id))
        .cloned()
        .collect();
    let hub_list: Vec<String> = hubs.iter().cloned().collect();
    let plain_read = async {
        if plain_ids.is_empty() {
            return Ok((vec![], vec![]));
        }
        graph
            .get_neighborhood(&plain_ids, 1)
            .await
            .map_err(SearchError::from)
    };
    let hub_read = async {
        if hub_list.is_empty() {
            return Ok((vec![], vec![]));
        }
        hub_neighbourhood(
            graph,
            &hub_list,
            node_name,
            node_name_filter_operator,
            ranking,
        )
        .await
    };
    let (plain, hub) = futures::join!(plain_read, hub_read);
    let (mut nodes, mut edges) = plain?;
    let (hub_nodes, hub_edges) = hub?;
    nodes.extend(hub_nodes);
    edges.extend(hub_edges);
    if !hubs.is_empty() {
        // A hub's bounded read and a neighbour's full one can return the
        // same edge: each key once, where it was first read, with the last
        // read's properties (Python's dict by key).
        edges = deduplicated_edges(edges);
    }
    Ok((nodes, edges))
}

/// Each `(source, target, relationship)` key of `edges` once, at the place
/// it first occurs, carrying the properties of its last occurrence.
fn deduplicated_edges(edges: Vec<EdgeData>) -> Vec<EdgeData> {
    let mut position: HashMap<EdgeKey, usize> = HashMap::new();
    let mut unique: Vec<EdgeData> = Vec::with_capacity(edges.len());
    for edge in edges {
        let key = (edge.0.clone(), edge.1.clone(), edge.2.clone());
        match position.get(&key) {
            Some(&index) => unique[index] = edge,
            None => {
                position.insert(key, unique.len());
                unique.push(edge);
            }
        }
    }
    unique
}

/// The entities with more than [`HUB_RELATIONS`] relations, found by a count
/// that stops just past it. Python's `_hub_ids`.
async fn hub_ids(
    graph: &dyn GraphDBTrait,
    entity_ids: &[String],
) -> Result<BTreeSet<String>, SearchError> {
    if entity_ids.is_empty() {
        return Ok(BTreeSet::new());
    }
    let counts = graph.count_relations(entity_ids, HUB_RELATIONS + 1).await?;
    Ok(entity_ids
        .iter()
        .filter(|id| counts.get(*id).copied().unwrap_or(0) > HUB_RELATIONS)
        .cloned()
        .collect())
}

/// What is read of hubs instead of their whole one-hop neighbourhood. Port of
/// Python's `_hub_neighborhood`.
///
/// Their type edges ([`GraphDBTrait::get_neighborhood_by_edge_types`] over
/// `is_a`); their relations to the nodes nearest the question
/// ([`GraphDBTrait::get_edges_between`]); and the edges between the
/// neighbours that leaves, the fact candidates a full read would have between
/// them.
///
/// The nearest nodes are the [`hub_nearest_nodes`] nodes of each scored
/// collection ([`NODE_VECTOR_COLLECTIONS`]) nearest the question in the whole
/// dataset (index searches, so the read does not grow with the hub or the
/// graph), the hubs themselves left out. A search scoped to a node set takes
/// the nearest nodes of that node set: a neighbour outside it is dropped
/// afterwards ([`keep_scoped_connections`]), so it must not take the place of
/// one inside it. A missing collection is an empty channel.
///
/// Not ported: where Python's stores can join the graph's edges to the stored
/// vectors in one statement (a unified engine with `HYBRID_SEARCH`: a
/// Postgres graph and pgvector in one database), an unscoped search takes the
/// hubs' own neighbours nearest the question instead. Rust has no unified
/// engine, so every backend takes the read above, which Python takes for
/// every other store and for every scoped search.
async fn hub_neighbourhood(
    graph: &dyn GraphDBTrait,
    hub_ids: &[String],
    node_name: Option<&[String]>,
    node_name_filter_operator: &str,
    ranking: &EdgeRankingQuery<'_>,
) -> Result<(Vec<GraphNode>, Vec<EdgeData>), SearchError> {
    let hubs: HashSet<&str> = hub_ids.iter().map(String::as_str).collect();
    let limit = hub_nearest_nodes(ranking.facts_reach);
    // Python's `sorted(set(NODE_VECTOR_COLLECTIONS.values()))`.
    let collections: BTreeMap<String, (&str, &str)> = NODE_VECTOR_COLLECTIONS
        .iter()
        .map(|&(_, (data_type, field))| (format!("{data_type}_{field}"), (data_type, field)))
        .collect();
    let searches = collections.values().map(|&(data_type, field)| {
        search_collection(
            ranking.vector_db,
            data_type,
            field,
            ranking.query_vector,
            limit,
            node_name,
            node_name_filter_operator,
        )
    });
    let mut nearest: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for hits in futures::future::try_join_all(searches).await? {
        for hit in &hits {
            if let Some(id) = result_id(hit)
                && !hubs.contains(id.as_str())
                && seen.insert(id.clone())
            {
                nearest.push(id);
            }
        }
    }

    let type_edges = [IS_A_RELATIONSHIP.to_string()];
    let (types, relations) = futures::join!(
        graph.get_neighborhood_by_edge_types(hub_ids, &type_edges),
        graph.get_edges_between(hub_ids, &nearest),
    );
    let (mut nodes, mut edges) = types?;
    let (relation_nodes, relation_edges) = relations?;
    let mut neighbours: Vec<String> = Vec::new();
    let mut listed: HashSet<&str> = HashSet::new();
    for (source, target, _, _) in &relation_edges {
        for end in [source, target] {
            if !hubs.contains(end.as_str()) && listed.insert(end.as_str()) {
                neighbours.push(end.clone());
            }
        }
    }
    let (between_nodes, between_edges) = if neighbours.is_empty() {
        (vec![], vec![])
    } else {
        graph.get_edges_between(&neighbours, &neighbours).await?
    };
    nodes.extend(relation_nodes);
    nodes.extend(between_nodes);
    edges.extend(relation_edges);
    edges.extend(between_edges);
    Ok((nodes, edges))
}

/// A rebuilt `(source, edge, target)` connection triple.
type Triple = (NodeLite, EdgeLite, NodeLite);

/// The one-hop neighbourhood of the entity hits, as connection triples.
///
/// Each edge is one triple, referred to by its index: an edge two matched
/// entities share is one connection in both their lists (Python shares the
/// tuple object), so it is ranked once and listed once among the facts.
#[derive(Debug, Default)]
struct Neighbourhood {
    triples: Vec<Triple>,
    /// Entity id -> the indices of its connections.
    by_entity: HashMap<String, Vec<usize>>,
    /// The indices of the edges between two neighbours, which touch no entity.
    between_neighbours: Vec<usize>,
}

/// Drop 1-hop neighbours that are not in the requested node set.
///
/// Port of `_keep_scoped_connections` (`entities.py`). `is a` type edges
/// stay: EntityType nodes usually have no `belongs_to_set`. Unscoped searches
/// are unchanged.
fn keep_scoped_connections(
    neighbourhood: &mut Neighbourhood,
    node_name: Option<&[String]>,
    node_name_filter_operator: &str,
) {
    let Some(names) = node_name.filter(|names| !names.is_empty()) else {
        return;
    };
    let triples = &neighbourhood.triples;
    for (entity_id, connections) in &mut neighbourhood.by_entity {
        connections.retain(|&index| {
            connection_in_scope(entity_id, &triples[index], names, node_name_filter_operator)
        });
    }
}

/// Port of `_connection_in_scope` (`entities.py`): a type edge is always in
/// scope; otherwise the neighbour — the endpoint that is not `entity_id` —
/// must pass the node filter.
fn connection_in_scope(
    entity_id: &str,
    (source, edge, target): &Triple,
    node_name: &[String],
    node_name_filter_operator: &str,
) -> bool {
    let relationship = edge.relationship_name.as_ref().and_then(display_value);
    if is_type_relationship(relationship.as_deref()) {
        return true;
    }
    let source_id = source.get("id").and_then(display_value);
    let neighbor = if source_id.as_deref() == Some(entity_id) {
        target
    } else {
        source
    };
    payload_matches_node_filter(neighbor, Some(node_name), node_name_filter_operator)
}

/// The ids of the nodes the entities' kept connections reach (both ends).
fn kept_node_ids(neighbourhood: &Neighbourhood) -> HashSet<String> {
    neighbourhood
        .by_entity
        .values()
        .flatten()
        .flat_map(|&index| {
            let (source, _, target) = &neighbourhood.triples[index];
            [source, target]
        })
        .filter_map(|node| node.get("id").and_then(display_value))
        .collect()
}

/// The edges between two neighbours that the entities' kept connections
/// still reach. Port of `_between_kept_neighbours` (`entities.py`).
fn between_kept_neighbours(neighbourhood: &Neighbourhood) -> Vec<usize> {
    let kept = kept_node_ids(neighbourhood);
    let reached = |node: &NodeLite| {
        node.get("id")
            .and_then(display_value)
            .is_some_and(|id| kept.contains(&id))
    };
    neighbourhood
        .between_neighbours
        .iter()
        .copied()
        .filter(|&index| {
            let (source, _, target) = &neighbourhood.triples[index];
            reached(source) && reached(target)
        })
        .collect()
}

/// Query distance of the entities and of every scorable neighbour, by node id.
///
/// Port of `score_neighborhood` (`entities.py`). The entity hits bring their
/// search distance (`1 - similarity`: Rust's vector stores report a
/// similarity where Python's report a distance). Neighbours of a type in
/// [`NODE_VECTOR_COLLECTIONS`] are scored by id against the vectors already
/// stored; nothing is embedded. A neighbour without a stored vector is left
/// out (its edges rank unscored) and logged. A vector store that cannot score
/// by id leaves every neighbour out, and so does a failed scoring call, which
/// is logged.
async fn score_neighborhood(
    vector_db: &dyn VectorDB,
    entity_hits: &[SearchItem],
    neighbourhood: &Neighbourhood,
    query_vector: &[f32],
) -> HashMap<String, f32> {
    let mut distances: HashMap<String, f32> = entity_hits
        .iter()
        .filter_map(|hit| Some((result_id(hit)?, 1.0 - hit.score?)))
        .collect();

    let mut ids_by_collection: BTreeMap<(&str, &str), BTreeSet<String>> = BTreeMap::new();
    for &index in neighbourhood.by_entity.values().flatten() {
        let (source, _, target) = &neighbourhood.triples[index];
        for node in [source, target] {
            let Some(node_id) = node.get("id").and_then(display_value) else {
                continue;
            };
            let node_type = node.get("type").and_then(display_value);
            let collection = NODE_VECTOR_COLLECTIONS
                .iter()
                .find(|(name, _)| node_type.as_deref() == Some(*name))
                .map(|(_, collection)| *collection);
            if let Some(collection) = collection
                && !distances.contains_key(&node_id)
            {
                ids_by_collection
                    .entry(collection)
                    .or_default()
                    .insert(node_id);
            }
        }
    }
    if ids_by_collection.is_empty() {
        return distances;
    }

    let scorings = ids_by_collection.iter().map(|(&(data_type, field), ids)| {
        let ids: Vec<Uuid> = ids
            .iter()
            .filter_map(|id| Uuid::parse_str(id).ok())
            .collect();
        async move {
            vector_db
                .score_by_ids(data_type, field, &ids, query_vector)
                .await
        }
    });
    let mut scored = Vec::with_capacity(ids_by_collection.len());
    for result in futures::future::join_all(scorings).await {
        match result {
            Ok(Some(hits)) => scored.push(hits),
            Ok(None) => {
                tracing::debug!(
                    "Vector store cannot score by id; neighbourhood edges are ranked unscored"
                );
                return distances;
            }
            Err(error) => {
                tracing::warn!(
                    %error,
                    "Scoring the neighbourhood failed; its edges are ranked unscored"
                );
                return distances;
            }
        }
    }

    for ((&(data_type, field), ids), hits) in ids_by_collection.iter().zip(scored) {
        let found: HashMap<String, f32> = hits
            .into_iter()
            .map(|hit| (hit.id.to_string(), 1.0 - hit.score))
            .collect();
        let missing = ids.iter().filter(|id| !found.contains_key(*id)).count();
        distances.extend(found);
        if missing > 0 {
            tracing::warn!(
                missing,
                collection = %format!("{data_type}_{field}"),
                "connected node(s) have no vector; their edges are ranked unscored"
            );
        }
    }
    distances
}

/// An edge bullet with the query distance it is ranked by; `None` when no
/// endpoint has a distance.
#[derive(Debug, Clone)]
struct RankedEdge {
    bullet: EdgeBullet,
    distance: Option<f32>,
}

/// The ranked edge of each triple of `every_edge`, by triple index; `None` for
/// a triple that shows no bullet (no text, see [`edge_bullet`]).
///
/// Port of `_rank_edges` (`entities.py`). An edge two matched entities share
/// is one triple, so it is read once. Its words are weighed over every
/// distinct relation text among `every_edge` ([`relation_text_matches`]).
fn rank_edges(
    query: &str,
    triples: &[Triple],
    every_edge: &[usize],
    distances: &HashMap<String, f32>,
) -> HashMap<usize, Option<RankedEdge>> {
    let mut bullets: HashMap<usize, Option<EdgeBullet>> = HashMap::new();
    for &index in every_edge {
        bullets.entry(index).or_insert_with(|| {
            let (source, edge, target) = &triples[index];
            edge_bullet(source, edge, target)
        });
    }
    let mut distinct: Vec<&str> = Vec::new();
    let mut seen: HashSet<&str> = HashSet::new();
    for index in every_edge {
        if let Some(Some(bullet)) = bullets.get(index)
            && seen.insert(bullet.text.as_str())
        {
            distinct.push(bullet.text.as_str());
        }
    }
    let text_matches: HashMap<&str, f32> = distinct
        .iter()
        .copied()
        .zip(relation_text_matches(query, &distinct))
        .collect();

    let distance_of = |node: &NodeLite| {
        node.get("id")
            .and_then(display_value)
            .and_then(|id| distances.get(&id).copied())
    };
    bullets
        .iter()
        .map(|(&index, bullet)| {
            let ranked = bullet.as_ref().map(|bullet| {
                let (source, _, target) = &triples[index];
                let relationship = bullet.relationship.as_deref();
                RankedEdge {
                    distance: edge_distance(
                        // A chunk's contains edge is ranked like any other edge
                        // here (the mean of its ends), not by the chunk's
                        // distance: every chunk about the entity is near a
                        // question about it, so the chunk's distance would rank
                        // those mentions above the entity's own relations.
                        relationship.filter(|name| *name != CONTAINS_RELATIONSHIP),
                        source.get("type").and_then(display_value).as_deref(),
                        distance_of(source),
                        distance_of(target),
                        text_matches
                            .get(bullet.text.as_str())
                            .copied()
                            .unwrap_or(0.0),
                    ),
                    bullet: bullet.clone(),
                }
            });
            (index, ranked)
        })
        .collect()
}

/// One ranked edge per distinct connection of `connections`, in the given
/// order; connections without a bullet left out.
///
/// Port of `_deduplicated_bullets` (`entities.py`). Dedupe runs on two
/// **independent** tracks: a keyed `(source_id, relationship, target_id)` set
/// and a text-only set — a keyed bullet is never checked against the text set
/// or vice versa.
fn deduplicated<'a>(
    connections: &[usize],
    ranked: &'a HashMap<usize, Option<RankedEdge>>,
) -> Vec<&'a RankedEdge> {
    let mut edges = Vec::new();
    let mut seen_keys: HashSet<(String, String, String)> = HashSet::new();
    let mut seen_texts: HashSet<&str> = HashSet::new();
    for index in connections {
        let Some(Some(edge)) = ranked.get(index) else {
            continue;
        };
        let fresh = match edge_dedupe_key(&edge.bullet) {
            Some(key) => seen_keys.insert(key),
            None => seen_texts.insert(edge.bullet.text.as_str()),
        };
        if fresh {
            edges.push(edge);
        }
    }
    edges
}

/// Build ranked, deduped, capped edge bullets for one entity's connections.
///
/// Port of `_edge_bullets_from_connections` (`entities.py`). `max_edges == 0`
/// yields `[]`. The deduped bullets are sorted stably by [`edge_sort_key`]
/// (type edges, then nearest first, then unscored in graph order); then one
/// `contains` bullet is kept per text — every chunk that mentions an entity
/// has a contains edge with the same text, and repeating it would fill the
/// window with one fact; the nearest is kept — and the list is cut to
/// `max_edges`.
///
/// Diverging from Python, a chunk-mention bullet (see [`is_chunk_mention`])
/// repeating the entity's `description` — the line the block already prints
/// under its header — is dropped, its dedupe id returned as the second value
/// so the facts lane does not print it a third time.
fn edge_bullets_from_connections(
    connections: &[usize],
    ranked: &HashMap<usize, Option<RankedEdge>>,
    max_edges: usize,
    description: Option<&str>,
) -> (Vec<EdgeBullet>, Vec<String>) {
    if max_edges == 0 {
        return (vec![], vec![]);
    }

    let mut candidates = deduplicated(connections, ranked);
    candidates.sort_by(|left, right| edge_sort_key(left).total_cmp_key(&edge_sort_key(right)));

    let mut edges: Vec<EdgeBullet> = Vec::new();
    let mut covered_edge_type_ids: Vec<String> = Vec::new();
    let mut shown_mentions: HashSet<&str> = HashSet::new();
    for candidate in candidates {
        let bullet = &candidate.bullet;
        if is_chunk_mention(bullet)
            && description.is_some_and(|description| mention_repeats(&bullet.text, description))
        {
            covered_edge_type_ids.extend(bullet.edge_type_id.clone());
            continue;
        }
        if edges.len() == max_edges {
            continue;
        }
        if bullet.relationship.as_deref() == Some(CONTAINS_RELATIONSHIP)
            && !shown_mentions.insert(bullet.text.as_str())
        {
            continue;
        }
        edges.push(bullet.clone());
    }
    (edges, covered_edge_type_ids)
}

/// The fact candidates: every edge of `every_edge` once, nearest to the query
/// first, unscored last in their given order, as items fact selection reads
/// (`{"id": dedupe id, "text", "dataset_ids"}`); an edge without a dedupe id
/// is left out, as Python's `fact_candidates` leaves it.
///
/// Port of `_fact_bullets` + `fact_candidates` (`entities.py`, `facts.py`).
/// Rust-only: each carries the dataset membership of the entities it was read
/// for — those that list it, or for an edge between two neighbours those
/// whose connections reach either end — since the fact has no vector row of
/// its own to carry one.
fn fact_candidates(
    every_edge: &[usize],
    ranked: &HashMap<usize, Option<RankedEdge>>,
    neighbourhood: &Neighbourhood,
    between: &[usize],
    entities: &[EntityResult],
) -> Vec<SearchItem> {
    let membership_of: HashMap<&str, &[String]> = entities
        .iter()
        .map(|entity| (entity.id.as_str(), entity.dataset_ids.as_slice()))
        .collect();
    let mut readers: HashMap<usize, BTreeSet<&str>> = HashMap::new();
    let mut readers_of_node: HashMap<String, BTreeSet<&str>> = HashMap::new();
    for (entity_id, connections) in &neighbourhood.by_entity {
        for &index in connections {
            readers.entry(index).or_default().insert(entity_id.as_str());
            let (source, _, target) = &neighbourhood.triples[index];
            for node in [source, target] {
                if let Some(id) = node.get("id").and_then(display_value) {
                    readers_of_node
                        .entry(id)
                        .or_default()
                        .insert(entity_id.as_str());
                }
            }
        }
    }
    for &index in between {
        let (source, _, target) = &neighbourhood.triples[index];
        let entry = readers.entry(index).or_default();
        for node in [source, target] {
            if let Some(ids) = node
                .get("id")
                .and_then(display_value)
                .and_then(|id| readers_of_node.get(&id))
            {
                entry.extend(ids.iter().copied());
            }
        }
    }

    let mut indexed: Vec<(usize, &RankedEdge)> = Vec::new();
    let mut seen_keys: HashSet<(String, String, String)> = HashSet::new();
    let mut seen_texts: HashSet<&str> = HashSet::new();
    for &index in every_edge {
        let Some(Some(edge)) = ranked.get(&index) else {
            continue;
        };
        let fresh = match edge_dedupe_key(&edge.bullet) {
            Some(key) => seen_keys.insert(key),
            None => seen_texts.insert(edge.bullet.text.as_str()),
        };
        if fresh {
            indexed.push((index, edge));
        }
    }
    indexed.sort_by(|(_, left), (_, right)| {
        distance_key(left.distance).total_cmp_key(&distance_key(right.distance))
    });

    indexed
        .into_iter()
        .filter_map(|(index, edge)| {
            let id = edge.bullet.edge_type_id.clone()?;
            let mut dataset_ids: Vec<&str> = readers
                .get(&index)
                .into_iter()
                .flatten()
                .filter_map(|entity_id| membership_of.get(entity_id))
                .flat_map(|ids| ids.iter().map(String::as_str))
                .collect();
            dataset_ids.sort_unstable();
            dataset_ids.dedup();
            Some(SearchItem {
                id: Uuid::parse_str(&id).ok(),
                score: None,
                payload: json!({
                    "id": id,
                    "text": edge.bullet.text,
                    "dataset_ids": dataset_ids,
                }),
            })
        })
        .collect()
}

/// A sort key of a group and a distance, compared group first, then distance
/// with [`f32::total_cmp`] (a NaN distance sorts after every real one).
#[derive(Debug, Clone, Copy)]
struct SortKey(u8, f32);

impl SortKey {
    fn total_cmp_key(&self, other: &Self) -> std::cmp::Ordering {
        self.0.cmp(&other.0).then(self.1.total_cmp(&other.1))
    }
}

/// Scored edges first, nearest first; unscored edges after them. Python's
/// `_distance_key`.
fn distance_key(distance: Option<f32>) -> SortKey {
    match distance {
        Some(distance) => SortKey(0, distance),
        None => SortKey(1, 0.0),
    }
}

/// Type edges first, then edges by query distance, then unscored edges.
///
/// Port of `_edge_sort_key` (`entities.py`), minus the pinned-class and
/// authoritative-source orderings, which Rust has no ontology pinning or
/// schema alignment for.
fn edge_sort_key(edge: &RankedEdge) -> SortKey {
    if is_type_edge(&edge.bullet) {
        return SortKey(0, 0.0);
    }
    let SortKey(group, distance) = distance_key(edge.distance);
    SortKey(1 + group, distance)
}

/// Whether a bullet is a chunk→entity `contains` edge carrying the
/// `"Document chunk mentions {name}: {description}"` text.
fn is_chunk_mention(bullet: &EdgeBullet) -> bool {
    bullet
        .relationship
        .as_deref()
        .is_some_and(|relationship| relationship.trim().eq_ignore_ascii_case("contains"))
        && bullet.text.starts_with(CONTAINS_FACT_PREFIX)
}

/// Whether a chunk-mention text's description part is `description`.
fn mention_repeats(text: &str, description: &str) -> bool {
    let description = description.trim();
    !description.is_empty()
        && text
            .trim_end()
            .strip_suffix(description)
            .is_some_and(|head| head.ends_with(": "))
}

/// Resolve a single entity hit into an [`EntityResult`] with empty edges.
///
/// Port of `_entity_from_result` (`entities.py:165-177`). `name` falls back
/// `name` → `text` → `id`, never empty. `text` is where the indexer puts the
/// entity's name, as Python's `IndexSchema` does; a row written before the
/// indexer carried it resolves to its id.
///
/// `description` is never read from the payload (SDK-1039, D1). Python fills
/// it from the graph seed, and only for entities whose facts were reviewed
/// (`conflicts_reviewed_at`, `entities.py:129-159`, SDK-880); Rust has no fact
/// review, so no entity qualifies and the description line is absent, as it
/// is in Python for every unreviewed entity. Rows Rust wrote before SDK-1039
/// still carry a `description` key; ignoring it keeps their output the same as
/// for new rows.
fn entity_from_result(item: &SearchItem) -> EntityResult {
    let result_payload = payload(item);
    let entity_id = result_id(item).unwrap_or_default();

    let id_value = Value::String(entity_id.clone());
    let mut name_candidates: Vec<&Value> = Vec::new();
    if let Some(value) = result_payload.get("name") {
        name_candidates.push(value);
    }
    if let Some(value) = result_payload.get("text") {
        name_candidates.push(value);
    }
    name_candidates.push(&id_value);
    let name = first_display_value(&name_candidates).unwrap_or_default();

    EntityResult {
        id: entity_id,
        name,
        description: None,
        entity_type: entity_type(result_payload),
        edges: vec![],
        covered_edge_type_ids: vec![],
        dataset_ids: dataset_membership(item),
    }
}

/// Resolve an entity's domain type from a payload/entity object.
///
/// Port of `_entity_type` (`entities.py:201-206`): the first nonblank
/// `display_value` of `is_a` then `type`, suppressing the payload's structural
/// type; else `None`.
///
/// Python suppresses `"IndexSchema"`, the class every one of its vector rows
/// is written as, and so do Rust's rows since SDK-1039. A Rust row written
/// before then carries the indexed DataPoint's class instead — `"Entity"` on
/// `Entity_name` — so that is suppressed too (D6: old payloads stay readable).
/// Neither side's payload carries a domain type under these keys, so the
/// header is `### {name}` on both.
fn entity_type(result_payload: &Value) -> Option<String> {
    for key in ["is_a", "type"] {
        if let Some(value) = result_payload.get(key)
            && let Some(entity_type) = display_value(value)
            && !is_structural_type(&entity_type)
        {
            return Some(entity_type);
        }
    }
    None
}

/// Whether `value` names the vector row's schema class rather than a domain
/// type — see [`entity_type`].
fn is_structural_type(value: &str) -> bool {
    matches!(value, "IndexSchema" | "Entity")
}

/// Rebuild per-entity `(source, edge, target)` connection triples from the flat
/// one-hop subgraph, and the edges between two neighbours apart.
///
/// Port of `_partition_neighborhood` (`entities.py`). Each seed id gets an
/// (initially empty) connection list. A triple is listed under its
/// `source_id` (when that id is a seed) and under its `target_id` (when that
/// id is a seed **and** differs from `source_id`, deduping self-loops). An
/// edge with neither endpoint among the seeds goes to `between_neighbours`.
fn partition_neighborhood(
    entity_ids: &[String],
    nodes: Vec<GraphNode>,
    edges: Vec<EdgeData>,
) -> Neighbourhood {
    let mut nodes_by_id: HashMap<String, Value> = HashMap::new();
    for (id, data) in nodes {
        let mut object = Map::new();
        object.insert("id".to_string(), Value::String(id.clone()));
        for (key, value) in data {
            object.insert(key.into_owned(), value);
        }
        nodes_by_id.insert(id, Value::Object(object));
    }

    let mut neighbourhood = Neighbourhood {
        by_entity: entity_ids
            .iter()
            .map(|id| (id.clone(), Vec::new()))
            .collect(),
        ..Neighbourhood::default()
    };

    for (source_id, target_id, relationship_name, properties) in edges {
        let source = nodes_by_id
            .get(&source_id)
            .cloned()
            .unwrap_or_else(|| Value::Object(id_only_object(&source_id)));
        let target = nodes_by_id
            .get(&target_id)
            .cloned()
            .unwrap_or_else(|| Value::Object(id_only_object(&target_id)));

        let mut property_object = Map::new();
        for (key, value) in properties {
            property_object.insert(key.into_owned(), value);
        }
        let edge = EdgeLite {
            relationship_name: Some(Value::String(relationship_name)),
            edge_text: None,
            properties: Some(Value::Object(property_object)),
        };
        let index = neighbourhood.triples.len();
        neighbourhood.triples.push((source, edge, target));

        let mut listed = false;
        if let Some(list) = neighbourhood.by_entity.get_mut(&source_id) {
            list.push(index);
            listed = true;
        }
        if target_id != source_id
            && let Some(list) = neighbourhood.by_entity.get_mut(&target_id)
        {
            list.push(index);
            listed = true;
        }
        if !listed {
            neighbourhood.between_neighbours.push(index);
        }
    }
    neighbourhood
}

/// A `{"id": id}` JSON object for a node absent from the neighborhood.
fn id_only_object(id: &str) -> Map<String, Value> {
    let mut object = Map::new();
    object.insert("id".to_string(), Value::String(id.to_string()));
    object
}

/// Render a single connection triple into an [`EdgeBullet`], or `None` to drop.
///
/// Port of `_edge_bullet` (`entities.py:262-281`). Text prefers the top-level
/// `edge_text` (absent from graph triples in practice, kept for fidelity),
/// then the nested `properties.edge_text`. Both SDKs' cognify now stamp an
/// `edge_text` on every edge they write (`ensure_default_edge_properties`,
/// `crates/cognify/src/graph_extraction/edge_text.rs`), so what follows only
/// runs for edges written without one — rows from before that stamping, or
/// from a writer that skips it. For those this diverges deliberately from
/// Python, in rendering only, not in the byte-identical prompt *template*:
///
/// 1. A structural chunk→entity `contains` edge whose source carries no name
///    is dropped outright — see [`is_unnamed_contains_edge`].
/// 2. The synthesized fallback reads as a sentence, e.g. `"Alice is a
///    person."`, via [`render_edge_sentence`], instead of Python's
///    `"{source} -- {relationship} -- {target}"` triple — the same shape the
///    write-time stamp gives the edges that have text.
///
/// If nothing is renderable the bullet is dropped. `edge_type_id` is
/// recomputed via [`connection_edge_type_id`] (edge-text-first), never from
/// the raw relationship name.
fn edge_bullet(source: &NodeLite, edge: &EdgeLite, target: &NodeLite) -> Option<EdgeBullet> {
    let relationship = edge.relationship_name.as_ref().and_then(display_value);
    let source_label = node_label(source);
    let target_label = node_label(target);

    let mut text = edge
        .edge_text
        .as_ref()
        .and_then(display_value)
        .or_else(|| nested_edge_text(edge));
    if text.is_none() && is_unnamed_contains_edge(source, relationship.as_deref()) {
        return None;
    }
    if text.is_none()
        && let (Some(source_label), Some(relationship), Some(target_label)) =
            (&source_label, &relationship, &target_label)
    {
        text = Some(render_edge_sentence(
            source_label,
            relationship,
            target_label,
        ));
    }
    let text = text?;

    Some(EdgeBullet {
        text,
        source: source_label,
        target: target_label,
        source_id: source.get("id").and_then(display_value),
        relationship,
        target_id: target.get("id").and_then(display_value),
        edge_type_id: connection_edge_type_id(edge),
        edge_object_id: bullet_edge_object_id(source, edge, target),
    })
}

/// [`EdgeBullet::edge_object_id`]: the stored `edge_object_id`, else the id
/// the edge's triple generates when both endpoint ids and the relationship
/// name are strings.
fn bullet_edge_object_id(source: &NodeLite, edge: &EdgeLite, target: &NodeLite) -> Option<String> {
    let stored = edge
        .properties
        .as_ref()
        .and_then(Value::as_object)
        .and_then(|map| map.get("edge_object_id"));
    if let Some(id) = stored.and_then(display_value) {
        return Some(id);
    }
    let source_id = source.get("id").and_then(Value::as_str)?;
    let target_id = target.get("id").and_then(Value::as_str)?;
    let relationship = edge.relationship_name.as_ref().and_then(Value::as_str)?;
    Some(edge_object_id_of(source_id, target_id, relationship, None))
}

/// Whether `(source, relationship)` is a structural chunk→entity `contains`
/// edge whose source carries no name. [`edge_bullet`] drops such an edge
/// only when it also has no `edge_text` — noise for the prompt.
///
/// `DocumentChunk::relationships()` (`crates/cognify/src/graph_extraction/extractable.rs`)
/// emits a `contains` edge from every chunk to every entity it mentions.
/// `DocumentChunk` has no `name` field (`crates/models/src/document_chunk.rs`),
/// so [`node_label`] falls back to the chunk's id. Before cognify stamped
/// `edge_text` on these edges, the synthesized bullet asserted that one UUID
/// "contains" an entity: `ecb1240e-1b45-54cf-bdca-0cfca21971e9 contains
/// Alice.` Relabelling the chunk would not rescue it either — a chunk preview
/// followed by "contains Alice" is not a fact the model can answer from — so
/// the bullet is dropped.
///
/// An edge that *does* carry `edge_text` is kept. Python writes
/// `"Document chunk mentions {name}: {description}"` there, and so does Rust
/// cognify now; for a Python-written store (the cross-read case) that line
/// may be the only one carrying the entity's description.
///
/// cognee-rs#245 first made [`node_label`] refuse any bare-UUID label, then
/// deliberately removed that guard before merging, keeping UUID-labelled
/// bullets on the grounds that Python rendered them the same way. It does
/// not: Python stamps an `edge_text` on every edge at write time, so its
/// `contains` bullets carry a sentence, never a chunk's UUID.
fn is_unnamed_contains_edge(source: &NodeLite, relationship: Option<&str>) -> bool {
    let is_contains = relationship
        .is_some_and(|relationship| relationship.trim().eq_ignore_ascii_case("contains"));
    is_contains && source.get("name").and_then(display_value).is_none()
}

/// Render a synthesized `(source, relationship, target)` triple as a
/// period-terminated sentence, e.g. `"Alice is a person."`.
///
/// The read-time counterpart of the sentence cognify stamps as `edge_text`
/// at write time (Python `_build_fallback_edge_text`,
/// `prepare_edges_for_storage.py:85-98`), used for edges written without
/// one — prose is easier for a small on-device model to read than the
/// `"{source} -- {relationship} -- {target}"` triple Python renders here.
/// The relationship label is normalized the same way [`is_type_relationship`]
/// does (lowercase, `_`/`-` → space, whitespace-collapsed); Python's
/// write-time sentence only maps `_` and keeps case, which is identical for
/// cognify's snake_case names. Labels are rendered as-is.
fn render_edge_sentence(source: &str, relationship: &str, target: &str) -> String {
    let relationship_words = relationship
        .to_lowercase()
        .replace(['_', '-'], " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    format!("{source} {relationship_words} {target}.")
}

/// The dedupe key for a bullet, or `None` when any component is blank.
///
/// Port of `_edge_dedupe_key` (`entities.py:284-290`).
fn edge_dedupe_key(edge: &EdgeBullet) -> Option<(String, String, String)> {
    match (&edge.source_id, &edge.relationship, &edge.target_id) {
        (Some(source_id), Some(relationship), Some(target_id)) => {
            Some((source_id.clone(), relationship.clone(), target_id.clone()))
        }
        _ => None,
    }
}

/// Whether a bullet is an `is a` / type edge.
///
/// Port of `_is_type_edge` (`entities.py:300-304`), minus its text fallback:
/// only the relationship decides, via [`is_type_relationship`] — the same
/// test [`connection_in_scope`] applies. Python also pins any bullet whose
/// text contains `" is a "`. Every real type edge is already caught by its
/// `is_a` relationship (`Entity::relationships`, the ontology expansion), so
/// the text test only ever adds false positives: `is_a_member_of` edges,
/// whose stamped sentence reads "Alice is a member of Club.", or
/// LLM-written text such as "Acme is a subsidiary of Globex." on a
/// `subsidiary_of` edge. Pinned ahead of the query-ranked bullets, those
/// crowd them out of the `max_edges` cut on exactly the hub entities most
/// often retrieved.
fn is_type_edge(edge: &EdgeBullet) -> bool {
    is_type_relationship(edge.relationship.as_deref())
}

/// Whether a relationship label names an `is a` / type edge.
///
/// Port of `_is_type_relationship` (`entities.py:297-301`): lowercase, `_`/`-`
/// → space, trimmed, compared to `"is a"`.
fn is_type_relationship(relationship: Option<&str>) -> bool {
    relationship.is_some_and(|relationship| {
        relationship.to_lowercase().replace(['_', '-'], " ").trim() == "is a"
    })
}

/// The nested `properties.edge_text` of an edge, or `None`.
///
/// Port of `_nested_edge_text` (`entities.py:307-311`).
fn nested_edge_text(edge: &EdgeLite) -> Option<String> {
    edge.properties
        .as_ref()
        .and_then(Value::as_object)
        .and_then(|map| map.get("edge_text"))
        .and_then(display_value)
}

/// A node's display label: its `name`, then its `id`.
///
/// Port of `_node_label` (`entities.py:314-315`).
fn node_label(node: &NodeLite) -> Option<String> {
    let mut candidates: Vec<&Value> = Vec::new();
    if let Some(value) = node.get("name") {
        candidates.push(value);
    }
    if let Some(value) = node.get("id") {
        candidates.push(value);
    }
    first_display_value(&candidates)
}

/// The header of the entity section.
///
/// It used to read `"## Relevant entities"`. What the bullets under it
/// actually are is an extraction pass's opinion — an LLM's or, on the
/// extractor-only path, a relation head that pairs type-compatible entities by
/// salience and whose precision on `born_in`-style labels is near zero. So
/// what the section offers is a list of names worth looking for in the
/// passages, not a set of established facts, and the header now says so.
///
/// Measured on Gemma 3 1B and Gemma 4 E2B over the Alice corpus: with the old
/// header, "Where was Alice born?" was answered confidently from a bogus
/// `born_in` edge; with this one, both models answer "the provided context
/// does not state where Alice was born." The caveat has to travel with the
/// content, because the model reads this section thousands of tokens away from
/// the system prompt — saying the same thing in the system prompt instead
/// changed nothing.
pub(crate) const ENTITIES_SECTION_HEADER: &str =
    "## Automatically extracted entity hints (may be inaccurate)";

/// Render the entity blocks as the entity markdown section.
///
/// Port of `format_entities` (`entities.py:158-166`). Empty if no entity yields a
/// nonempty block; otherwise an [`ENTITIES_SECTION_HEADER`] header followed by
/// the blocks joined by a blank line.
pub(crate) fn format_entities(entities: &[EntityResult]) -> String {
    let blocks: Vec<String> = entities
        .iter()
        .map(format_entity)
        .filter(|block| !block.is_empty())
        .collect();
    if blocks.is_empty() {
        return String::new();
    }
    format!("{ENTITIES_SECTION_HEADER}\n{}", blocks.join("\n\n"))
}

/// Render a single entity block, or `""` when its name is blank.
///
/// Port of `_format_entity` (`entities.py:184-202`). Header is
/// `"### {name} ({type})"` or `"### {name}"` (a structural type, see [`is_structural_type`],
/// is suppressed), followed by the description line if present and one
/// `"- {text}"` per edge with nonblank text.
pub(crate) fn format_entity(entity: &EntityResult) -> String {
    let name = entity.name.trim();
    if name.is_empty() {
        return String::new();
    }

    let entity_type = entity
        .entity_type
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty() && !is_structural_type(value));
    let header = match entity_type {
        Some(entity_type) => format!("### {name} ({entity_type})"),
        None => format!("### {name}"),
    };

    let mut lines = vec![header];
    if let Some(description) = entity.description.as_deref().map(str::trim)
        && !description.is_empty()
    {
        lines.push(description.to_string());
    }
    for edge in &entity.edges {
        let edge_text = edge.text.trim();
        if !edge_text.is_empty() {
            lines.push(format!("- {edge_text}"));
        }
    }
    lines.join("\n")
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code — panics are acceptable failures"
)]
mod tests {
    use std::borrow::Cow;

    use async_trait::async_trait;
    use cognee_graph::{EdgeData, GraphDBError, GraphDBResult, GraphNode, MockGraphDB, NodeData};
    use serde_json::json;

    use cognee_vector::{MockVectorDB, VectorPoint};

    use super::*;

    fn entity_hit(payload: Value) -> SearchItem {
        SearchItem {
            id: None,
            score: None,
            payload,
        }
    }

    /// An `Entity_name` row as the Rust indexer writes it: the base
    /// DataPoint's keys (structural `"type": "Entity"`, `metadata`), plus
    /// `text` holding the entity's name and the indexer's own `entity_type`.
    fn rust_entity_hit() -> SearchItem {
        SearchItem {
            id: "53105ee7-4467-5f5e-a959-5632b495e0c6".parse().ok(),
            score: None,
            payload: json!({
                "id": "53105ee7-4467-5f5e-a959-5632b495e0c6",
                "type": "Entity",
                "field": "name",
                "text": "Alice",
                "entity_type": "person",
                "metadata": { "index_fields": ["name"], "original_node_id": "person:alice" },
            }),
        }
    }

    /// Renders as Python renders its `IndexSchema` row for the same entity:
    /// the name from `text`, and no type, since neither payload holds a domain
    /// type under `is_a`/`type`.
    #[test]
    fn a_rust_written_row_renders_as_python_renders_it() {
        let entity = entity_from_result(&rust_entity_hit());
        assert_eq!(entity.name, "Alice");
        assert_eq!(entity.entity_type, None);
        assert_eq!(format_entity(&entity), "### Alice");
    }

    /// Python's bullet carries `properties["edge_object_id"]`; an edge that
    /// stores none (written before cognify stamped it) gets the id its triple
    /// generates, the one Python's stamp would have stored.
    #[test]
    fn a_bullet_carries_the_edge_object_id() {
        let alice = json!({"id": "alice-id", "name": "Alice"});
        let acme = json!({"id": "acme-id", "name": "Acme"});
        let edge = |properties: Value| EdgeLite {
            relationship_name: Some(json!("works_at")),
            edge_text: None,
            properties: Some(properties),
        };

        let stamped = edge_bullet(
            &alice,
            &edge(json!({"edge_text": "Alice works at Acme.", "edge_object_id": "e-1"})),
            &acme,
        )
        .unwrap();
        assert_eq!(stamped.edge_object_id.as_deref(), Some("e-1"));

        let legacy = edge_bullet(&alice, &edge(json!({})), &acme).unwrap();
        assert_eq!(
            legacy.edge_object_id,
            Some(
                cognee_utils::id_generation::generate_edge_object_id(
                    "alice-id", "acme-id", "works_at"
                )
                .to_string()
            )
        );
    }

    #[test]
    fn an_entity_with_nothing_usable_still_renders_as_its_id() {
        let entity = entity_from_result(&entity_hit(json!({
            "id": "53105ee7-4467-5f5e-a959-5632b495e0c6",
            "type": "Entity",
        })));
        assert_eq!(entity.name, "53105ee7-4467-5f5e-a959-5632b495e0c6");
        assert_eq!(entity.entity_type, None);
    }

    /// Build the entities with no stored vectors (every neighbour unscored)
    /// and an empty query.
    async fn build(
        graph: &dyn GraphDBTrait,
        hits: &[SearchItem],
        max_edges: usize,
        node_name: Option<&[String]>,
    ) -> (Vec<EntityResult>, Vec<SearchItem>) {
        build_ranked(graph, &MockVectorDB::new(), hits, max_edges, node_name, "").await
    }

    /// Build the entities ranking their edges against `query` and the
    /// vectors `vector_db` stores, with the query vector `[1, 0]`.
    async fn build_ranked(
        graph: &dyn GraphDBTrait,
        vector_db: &dyn VectorDB,
        hits: &[SearchItem],
        max_edges: usize,
        node_name: Option<&[String]>,
        query: &str,
    ) -> (Vec<EntityResult>, Vec<SearchItem>) {
        let ranking = EdgeRankingQuery {
            vector_db,
            query,
            query_vector: &[1.0, 0.0],
            facts_reach: None,
        };
        build_entities(graph, hits, max_edges, node_name, "OR", &ranking).await
    }

    /// A store whose `(type, field)` collection holds a row per id at the
    /// given cosine distance from the query vector `[1, 0]`.
    async fn stored_vectors(rows: &[(&str, &str, Uuid, f32)]) -> MockVectorDB {
        let db = MockVectorDB::new();
        for &(data_type, field, id, distance) in rows {
            if !db.has_collection(data_type, field).await.unwrap() {
                db.create_collection(data_type, field, 2).await.unwrap();
            }
            let similarity = 1.0 - distance;
            let vector = vec![similarity, (1.0 - similarity * similarity).max(0.0).sqrt()];
            db.index_points(data_type, field, &[VectorPoint::new(id, vector)])
                .await
                .unwrap();
        }
        db
    }

    /// An entity hit with an id and a similarity score.
    fn scored_hit(id: Uuid, name: &str, similarity: Option<f32>) -> SearchItem {
        SearchItem {
            id: Some(id),
            score: similarity,
            payload: json!({"id": id.to_string(), "name": name}),
        }
    }

    /// Insert a `{id, name, type}` node into a MockGraphDB.
    async fn add_typed_node(graph: &MockGraphDB, id: Uuid, name: &str, node_type: &str) {
        graph
            .add_node_raw(json!({ "id": id.to_string(), "name": name, "type": node_type }))
            .await
            .unwrap();
    }

    fn bullet_texts(entity: &EntityResult) -> Vec<&str> {
        entity.edges.iter().map(|edge| edge.text.as_str()).collect()
    }

    fn fact_texts(facts: &[SearchItem]) -> Vec<&str> {
        facts
            .iter()
            .filter_map(|fact| fact.payload["text"].as_str())
            .collect()
    }

    /// Insert a `{id, name}` node into a MockGraphDB.
    async fn add_node(graph: &MockGraphDB, id: &str, name: &str) {
        graph
            .add_node_raw(json!({ "id": id, "name": name }))
            .await
            .unwrap();
    }

    /// Insert a directed edge (with optional `edge_text` property).
    async fn add_edge(
        graph: &MockGraphDB,
        src: &str,
        tgt: &str,
        rel: &str,
        edge_text: Option<&str>,
    ) {
        let mut props: HashMap<Cow<'static, str>, Value> = HashMap::new();
        if let Some(text) = edge_text {
            props.insert(Cow::from("edge_text"), json!(text));
        }
        graph.add_edge(src, tgt, rel, Some(props)).await.unwrap();
    }

    /// Build a bare [`EdgeBullet`] carrying only a relationship + text, for
    /// exercising [`is_type_edge`] in isolation.
    fn type_edge_bullet(relationship: Option<&str>, text: &str) -> EdgeBullet {
        EdgeBullet {
            text: text.to_string(),
            source: None,
            target: None,
            source_id: None,
            relationship: relationship.map(str::to_string),
            target_id: None,
            edge_type_id: None,
            edge_object_id: None,
        }
    }

    /// A graph double whose `get_neighborhood` always errors (fail-open test).
    struct FailingGraphDB {
        inner: MockGraphDB,
    }

    impl FailingGraphDB {
        fn new() -> Self {
            Self {
                inner: MockGraphDB::new(),
            }
        }
    }

    #[async_trait]
    impl GraphDBTrait for FailingGraphDB {
        async fn get_neighborhood(
            &self,
            _node_ids: &[String],
            _depth: usize,
        ) -> GraphDBResult<(Vec<GraphNode>, Vec<EdgeData>)> {
            Err(GraphDBError::QueryError("graph unavailable".into()))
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

    /// A graph double whose `get_neighborhood` panics if ever awaited — used to
    /// prove `build_entities` never touches the graph when no hit has an id.
    struct PanicOnNeighborhoodGraphDB {
        inner: MockGraphDB,
    }

    impl PanicOnNeighborhoodGraphDB {
        fn new() -> Self {
            Self {
                inner: MockGraphDB::new(),
            }
        }
    }

    #[async_trait]
    impl GraphDBTrait for PanicOnNeighborhoodGraphDB {
        async fn get_neighborhood(
            &self,
            _node_ids: &[String],
            _depth: usize,
        ) -> GraphDBResult<(Vec<GraphNode>, Vec<EdgeData>)> {
            panic!("get_neighborhood must not be called when no entity has an id");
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

    #[test]
    fn entity_name_falls_back_from_name_to_text_to_id() {
        let named = entity_from_result(&entity_hit(json!({"id": "entity-1", "name": "Named"})));
        assert_eq!(named.name, "Named");

        let texted = entity_from_result(&entity_hit(json!({"id": "entity-1", "text": "Texted"})));
        assert_eq!(texted.name, "Texted");

        let id_only = entity_from_result(&entity_hit(json!({"id": "entity-1"})));
        assert_eq!(id_only.name, "entity-1");
    }

    #[test]
    fn entity_type_prefers_is_a_and_suppresses_index_schema() {
        let payload = json!({"id": "e", "type": "IndexSchema", "is_a": "Office"});
        assert_eq!(entity_type(&payload), Some("Office".to_string()));

        let only_index = json!({"id": "e", "type": "IndexSchema"});
        assert_eq!(entity_type(&only_index), None);

        let domain = json!({"id": "e", "type": "Office"});
        assert_eq!(entity_type(&domain), Some("Office".to_string()));

        let only_entity = json!({"id": "e", "type": "Entity"});
        assert_eq!(entity_type(&only_entity), None);
    }

    #[tokio::test]
    async fn edge_text_explicit_and_synthesized_fallback() {
        let graph = MockGraphDB::new();
        add_node(&graph, "entity-1", "Source").await;
        add_node(&graph, "target-1", "Target").await;
        add_edge(&graph, "entity-1", "target-1", "REL", Some("Edge text")).await;
        let hits = vec![entity_hit(json!({"id": "entity-1", "name": "Entity"}))];
        let (entities, _) = build(&graph, &hits, 5, None).await;
        assert_eq!(entities[0].edges[0].text, "Edge text");

        let graph2 = MockGraphDB::new();
        add_node(&graph2, "entity-1", "Source").await;
        add_node(&graph2, "target-1", "Target").await;
        add_edge(&graph2, "entity-1", "target-1", "REL", None).await;
        let (entities, _) = build(&graph2, &hits, 5, None).await;
        assert_eq!(entities[0].edges[0].text, "Source rel Target.");
    }

    #[tokio::test]
    async fn duplicate_edges_removed_and_max_edges_caps_results() {
        // Blank relationship_name -> text-only dedupe track. Two "same" collapse,
        // "other" survives; cap of 1 keeps a single bullet.
        let graph = MockGraphDB::new();
        add_node(&graph, "entity-1", "Entity").await;
        add_node(&graph, "t1", "T1").await;
        add_node(&graph, "t2", "T2").await;
        add_node(&graph, "t3", "T3").await;
        add_edge(&graph, "entity-1", "t1", "", Some("same")).await;
        add_edge(&graph, "entity-1", "t2", "", Some("same")).await;
        add_edge(&graph, "entity-1", "t3", "", Some("other")).await;
        let hits = vec![entity_hit(json!({"id": "entity-1", "name": "Entity"}))];
        let (entities, _) = build(&graph, &hits, 1, None).await;
        let texts: Vec<&str> = entities[0].edges.iter().map(|e| e.text.as_str()).collect();
        assert_eq!(texts, ["same"]);
    }

    #[tokio::test]
    async fn same_edge_text_does_not_collapse_distinct_relationships() {
        // Distinct target_ids -> distinct dedupe keys -> both survive; the literal
        // duplicate triple (entity-1, REL, t1) collapses.
        let graph = MockGraphDB::new();
        add_node(&graph, "entity-1", "Entity").await;
        add_node(&graph, "t1", "T1").await;
        add_node(&graph, "t2", "T2").await;
        add_edge(&graph, "entity-1", "t1", "REL", Some("related")).await;
        add_edge(&graph, "entity-1", "t2", "REL", Some("related")).await;
        add_edge(&graph, "entity-1", "t1", "REL", Some("related")).await;
        let hits = vec![entity_hit(json!({"id": "entity-1", "name": "Entity"}))];
        let (entities, _) = build(&graph, &hits, 5, None).await;
        let target_ids: Vec<&str> = entities[0]
            .edges
            .iter()
            .filter_map(|e| e.target_id.as_deref())
            .collect();
        assert_eq!(target_ids, ["t1", "t2"]);
    }

    #[tokio::test]
    async fn is_a_edge_is_prioritized_before_edge_cap() {
        // Unranked is_a edge beats a ranked-looking owns edge for the single slot.
        let graph = MockGraphDB::new();
        add_node(&graph, "entity-1", "Lisbon office").await;
        add_node(&graph, "project-1", "HarborLens").await;
        add_node(&graph, "type-1", "Office").await;
        add_edge(
            &graph,
            "entity-1",
            "project-1",
            "owns",
            Some("Lisbon office owns HarborLens"),
        )
        .await;
        add_edge(
            &graph,
            "entity-1",
            "type-1",
            "is_a",
            Some("Lisbon office is a Office"),
        )
        .await;
        let hits = vec![entity_hit(json!({"id": "entity-1", "name": "Entity"}))];
        let (entities, _) = build(&graph, &hits, 1, None).await;
        let texts: Vec<&str> = entities[0].edges.iter().map(|e| e.text.as_str()).collect();
        assert_eq!(texts, ["Lisbon office is a Office"]);
    }

    /// Type edges first, then the scored edges nearest first: an edge's
    /// distance is the mean of its endpoints' stored-vector distances (the
    /// entity hit brings its own search distance). The Person node has no
    /// scorable type, so its type edge is pinned, not scored.
    #[tokio::test]
    async fn neighbour_distances_rank_entity_bullets() {
        let (alice, tennis, acme, person) = (
            Uuid::from_u128(1),
            Uuid::from_u128(2),
            Uuid::from_u128(3),
            Uuid::from_u128(4),
        );
        let graph = MockGraphDB::new();
        add_typed_node(&graph, alice, "Alice", "Entity").await;
        add_typed_node(&graph, tennis, "Tennis", "Entity").await;
        add_typed_node(&graph, acme, "Acme", "Entity").await;
        add_typed_node(&graph, person, "Person", "EntityType").await;
        let (alice_id, tennis_id, acme_id, person_id) = (
            alice.to_string(),
            tennis.to_string(),
            acme.to_string(),
            person.to_string(),
        );
        add_edge(
            &graph,
            &alice_id,
            &tennis_id,
            "plays",
            Some("Alice plays tennis."),
        )
        .await;
        add_edge(
            &graph,
            &alice_id,
            &acme_id,
            "works_at",
            Some("Alice works at Acme."),
        )
        .await;
        add_edge(&graph, &alice_id, &person_id, "is_a", None).await;
        let vectors = stored_vectors(&[
            ("Entity", "name", tennis, 0.9),
            ("Entity", "name", acme, 0.05),
        ])
        .await;
        let hits = vec![scored_hit(alice, "Alice", Some(0.9))];

        let (entities, facts) = build_ranked(&graph, &vectors, &hits, 5, None, "").await;
        assert_eq!(
            bullet_texts(&entities[0]),
            [
                "Alice is a Person.",
                "Alice works at Acme.",
                "Alice plays tennis."
            ]
        );
        // The fact candidates, nearest first: the type edge is not pinned
        // there, and takes Alice's distance alone (0.1), between works_at
        // (0.075) and plays (0.5).
        assert_eq!(
            fact_texts(&facts),
            [
                "Alice works at Acme.",
                "Alice is a Person.",
                "Alice plays tennis."
            ]
        );
    }

    /// The share of the query's words an edge's text carries brings it closer:
    /// two edges whose endpoints are equally near rank by their words.
    #[tokio::test]
    async fn a_relation_carrying_the_query_s_words_ranks_first() {
        let (alice, acme, oslo) = (Uuid::from_u128(1), Uuid::from_u128(2), Uuid::from_u128(3));
        let graph = MockGraphDB::new();
        add_typed_node(&graph, alice, "Alice", "Entity").await;
        add_typed_node(&graph, acme, "Acme", "Entity").await;
        add_typed_node(&graph, oslo, "Oslo", "Entity").await;
        add_edge(
            &graph,
            &alice.to_string(),
            &acme.to_string(),
            "works_at",
            Some("Alice works at Acme."),
        )
        .await;
        add_edge(
            &graph,
            &alice.to_string(),
            &oslo.to_string(),
            "has_office_in",
            Some("Alice has an office in Oslo."),
        )
        .await;
        let vectors =
            stored_vectors(&[("Entity", "name", acme, 0.3), ("Entity", "name", oslo, 0.3)]).await;
        let hits = vec![scored_hit(alice, "Alice", Some(0.7))];

        let (entities, _) =
            build_ranked(&graph, &vectors, &hits, 5, None, "Where is the office?").await;
        assert_eq!(
            bullet_texts(&entities[0]),
            ["Alice has an office in Oslo.", "Alice works at Acme."]
        );
        let (entities, _) =
            build_ranked(&graph, &vectors, &hits, 5, None, "Who works at Acme?").await;
        assert_eq!(
            bullet_texts(&entities[0]),
            ["Alice works at Acme.", "Alice has an office in Oslo."]
        );
    }

    /// A chunk's contains edge is ranked by the mean of its ends here, not by
    /// the chunk's own distance (Python's hybrid `_edge_bullet`): every chunk
    /// about the entity is near a question about it.
    #[tokio::test]
    async fn a_chunk_mention_is_ranked_by_both_ends_not_the_chunk() {
        let (alice, acme, chunk) = (Uuid::from_u128(1), Uuid::from_u128(2), Uuid::from_u128(3));
        let graph = MockGraphDB::new();
        add_typed_node(&graph, alice, "Alice", "Entity").await;
        add_typed_node(&graph, acme, "Acme", "Entity").await;
        graph
            .add_node_raw(
                json!({ "id": chunk.to_string(), "name": "chunk", "type": "DocumentChunk" }),
            )
            .await
            .unwrap();
        add_edge(
            &graph,
            &chunk.to_string(),
            &alice.to_string(),
            "contains",
            Some("Document chunk mentions Alice: a girl."),
        )
        .await;
        add_edge(
            &graph,
            &alice.to_string(),
            &acme.to_string(),
            "works_at",
            Some("Alice works at Acme."),
        )
        .await;
        // works_at: mean(0.5, 0.0) = 0.25; contains: mean(0.05, 0.5) = 0.275,
        // though the chunk alone (0.05) is nearer than either.
        let vectors = stored_vectors(&[
            ("Entity", "name", acme, 0.0),
            ("DocumentChunk", "text", chunk, 0.05),
        ])
        .await;
        let hits = vec![scored_hit(alice, "Alice", Some(0.5))];

        let (entities, _) = build_ranked(&graph, &vectors, &hits, 5, None, "").await;
        assert_eq!(
            bullet_texts(&entities[0]),
            [
                "Alice works at Acme.",
                "Document chunk mentions Alice: a girl."
            ]
        );
    }

    #[tokio::test]
    async fn a_scoped_search_drops_out_of_set_neighbours_but_keeps_type_edges() {
        // Python `_keep_scoped_connections` (entities.py:112-144).
        let graph = MockGraphDB::new();
        add_node(&graph, "alice-id", "Alice").await;
        graph
            .add_node_raw(json!({"id": "acme-id", "name": "Acme", "belongs_to_set": ["keep"]}))
            .await
            .unwrap();
        graph
            .add_node_raw(
                json!({"id": "umbrella-id", "name": "Umbrella", "belongs_to_set": ["drop"]}),
            )
            .await
            .unwrap();
        add_node(&graph, "person-id", "Person").await;
        add_edge(
            &graph,
            "alice-id",
            "acme-id",
            "works_at",
            Some("Alice works at Acme."),
        )
        .await;
        add_edge(
            &graph,
            "alice-id",
            "umbrella-id",
            "works_at",
            Some("Alice works at Umbrella."),
        )
        .await;
        add_edge(&graph, "alice-id", "person-id", "is_a", None).await;
        let hits = vec![entity_hit(json!({"id": "alice-id", "name": "Alice"}))];
        let keep = vec!["keep".to_string()];

        let (entities, facts) = build(&graph, &hits, 5, Some(&keep)).await;
        let bullets: Vec<&str> = entities[0].edges.iter().map(|e| e.text.as_str()).collect();
        assert!(bullets.contains(&"Alice works at Acme."), "{bullets:?}");
        assert!(bullets.contains(&"Alice is a Person."), "{bullets:?}");
        assert!(
            !bullets.contains(&"Alice works at Umbrella."),
            "{bullets:?}"
        );
        // The fact candidates come from the scoped connections only.
        assert!(fact_texts(&facts).contains(&"Alice works at Acme."));
        assert!(!fact_texts(&facts).contains(&"Alice works at Umbrella."));

        // Unscoped, the out-of-set neighbour is a bullet like any other.
        let (entities, _) = build(&graph, &hits, 5, None).await;
        assert_eq!(entities[0].edges.len(), 3);
    }

    #[tokio::test]
    async fn edge_between_two_retrieved_entities_appears_under_both() {
        let graph = MockGraphDB::new();
        add_node(&graph, "alice-id", "Alice").await;
        add_node(&graph, "acme-id", "Acme").await;
        add_edge(
            &graph,
            "alice-id",
            "acme-id",
            "works_at",
            Some("Alice works at Acme."),
        )
        .await;
        let hits = vec![
            entity_hit(json!({"id": "alice-id", "name": "Alice"})),
            entity_hit(json!({"id": "acme-id", "name": "Acme"})),
        ];
        let (entities, _) = build(&graph, &hits, 5, None).await;
        let bullet_texts: Vec<Vec<&str>> = entities
            .iter()
            .map(|e| e.edges.iter().map(|b| b.text.as_str()).collect())
            .collect();
        assert_eq!(
            bullet_texts,
            vec![vec!["Alice works at Acme."], vec!["Alice works at Acme."]]
        );
    }

    #[tokio::test]
    async fn malformed_row_skipped_without_dropping_entity() {
        // An edge whose target node is absent from the neighborhood: the entity
        // survives and the bullet uses the target id as its label.
        let graph = MockGraphDB::new();
        add_node(&graph, "entity-1", "Source").await;
        add_edge(&graph, "entity-1", "target-1", "REL", None).await;
        let hits = vec![entity_hit(json!({"id": "entity-1", "name": "Entity"}))];
        let (entities, _) = build(&graph, &hits, 5, None).await;
        assert_eq!(entities[0].name, "Entity");
        assert_eq!(entities[0].edges[0].text, "Source rel target-1.");
    }

    #[tokio::test]
    async fn a_chunk_contains_edge_with_an_unnamed_source_is_dropped() {
        // The real-world shape: a DocumentChunk node (no `name`, only `id` and
        // `text`) structurally `contains` an entity, with no edge_text (a row
        // written before cognify stamped one) — the bullet would otherwise
        // read "<chunk-uuid> contains Alice.".
        let graph = MockGraphDB::new();
        add_node(&graph, "alice-id", "Alice").await;
        graph
            .add_node_raw(json!({
                "id": "ecb1240e-1b45-54cf-bdca-0cfca21971e9",
                "type": "DocumentChunk",
                "text": "Alice sat by the March Hare.",
            }))
            .await
            .unwrap();
        add_edge(
            &graph,
            "ecb1240e-1b45-54cf-bdca-0cfca21971e9",
            "alice-id",
            "contains",
            None,
        )
        .await;
        let hits = vec![entity_hit(json!({"id": "alice-id", "name": "Alice"}))];
        let (entities, _) = build(&graph, &hits, 5, None).await;
        assert_eq!(entities[0].name, "Alice");
        assert!(entities[0].edges.is_empty(), "{:?}", entities[0].edges);
    }

    #[tokio::test]
    async fn a_chunk_contains_edge_with_edge_text_is_kept() {
        // The Python-written shape (and Rust's since cognify stamps
        // edge_text): the unnamed chunk source is irrelevant once the edge
        // carries text, which here is the only line holding the description.
        let mentions = "Document chunk mentions Alice: A curious girl.";
        let graph = MockGraphDB::new();
        add_node(&graph, "alice-id", "Alice").await;
        graph
            .add_node_raw(json!({
                "id": "ecb1240e-1b45-54cf-bdca-0cfca21971e9",
                "type": "DocumentChunk",
                "text": "Alice sat by the March Hare.",
            }))
            .await
            .unwrap();
        add_edge(
            &graph,
            "ecb1240e-1b45-54cf-bdca-0cfca21971e9",
            "alice-id",
            "contains",
            Some(mentions),
        )
        .await;
        let hits = vec![entity_hit(json!({"id": "alice-id", "name": "Alice"}))];
        let (entities, _) = build(&graph, &hits, 5, None).await;
        let bullets: Vec<&str> = entities[0].edges.iter().map(|e| e.text.as_str()).collect();
        assert_eq!(bullets, [mentions]);
    }

    /// Three chunks, each `contains` Alice under the same mention text — the
    /// shape Rust cognify writes for a much-mentioned entity.
    async fn graph_with_repeated_mentions(mention: &str) -> MockGraphDB {
        let graph = MockGraphDB::new();
        add_node(&graph, "alice-id", "Alice").await;
        add_node(&graph, "acme-id", "Acme").await;
        for chunk in ["chunk-1", "chunk-2", "chunk-3"] {
            graph
                .add_node_raw(json!({"id": chunk, "type": "DocumentChunk"}))
                .await
                .unwrap();
            add_edge(&graph, chunk, "alice-id", "contains", Some(mention)).await;
        }
        add_edge(
            &graph,
            "alice-id",
            "acme-id",
            "works_at",
            Some("Alice works at Acme."),
        )
        .await;
        graph
    }

    #[tokio::test]
    async fn repeated_chunk_mentions_collapse_to_one_bullet() {
        let mention = "Document chunk mentions Alice: A curious girl.";
        let graph = graph_with_repeated_mentions(mention).await;
        let hits = vec![entity_hit(json!({"id": "alice-id", "name": "Alice"}))];

        let (entities, _) = build(&graph, &hits, 5, None).await;
        let bullets: Vec<&str> = entities[0].edges.iter().map(|e| e.text.as_str()).collect();
        assert_eq!(bullets, [mention, "Alice works at Acme."]);
        assert!(entities[0].covered_edge_type_ids.is_empty());
    }

    /// SDK-1039, D1: a payload `description` — which rows Rust wrote before
    /// SDK-1039 carry — is not read. The entity shows no description line, as
    /// Python's does for every entity whose facts were not reviewed, and the
    /// chunk mention stays a bullet instead of being folded into that line.
    #[tokio::test]
    async fn a_payload_description_is_not_shown() {
        let mention = "Document chunk mentions Alice: A curious girl.";
        let graph = graph_with_repeated_mentions(mention).await;
        let hits = vec![entity_hit(json!({
            "id": "alice-id",
            "name": "Alice",
            "description": "A curious girl.",
        }))];

        let (entities, _) = build(&graph, &hits, 5, None).await;
        assert_eq!(entities[0].description, None);
        let bullets: Vec<&str> = entities[0].edges.iter().map(|e| e.text.as_str()).collect();
        assert_eq!(bullets, [mention, "Alice works at Acme."]);
        assert!(entities[0].covered_edge_type_ids.is_empty());
        assert_eq!(
            format_entity(&entities[0]),
            format!("### Alice\n- {mention}\n- Alice works at Acme.")
        );
    }

    #[test]
    fn mention_repeats_compares_the_whole_description_after_the_colon() {
        let text = "Document chunk mentions Alice: A curious girl.";
        assert!(mention_repeats(text, " A curious girl. "));
        assert!(!mention_repeats(text, "girl."));
        assert!(!mention_repeats(text, "   "));
    }

    #[tokio::test]
    async fn a_contains_edge_with_a_named_source_still_renders() {
        // The drop guard is scoped to an unnamed source, not to the
        // "contains" relationship itself.
        let graph = MockGraphDB::new();
        add_node(&graph, "alice-id", "Alice").await;
        add_node(&graph, "box-id", "Toolbox").await;
        add_edge(&graph, "box-id", "alice-id", "contains", None).await;
        let hits = vec![entity_hit(json!({"id": "alice-id", "name": "Alice"}))];
        let (entities, _) = build(&graph, &hits, 5, None).await;
        assert_eq!(entities[0].edges[0].text, "Toolbox contains Alice.");
    }

    #[test]
    fn render_edge_sentence_normalizes_the_relationship_into_words() {
        assert_eq!(
            render_edge_sentence("Alice", "is_a", "person"),
            "Alice is a person."
        );
        assert_eq!(
            render_edge_sentence("Alice", "WORKS-AT", "Acme"),
            "Alice works at Acme."
        );
    }

    #[tokio::test]
    async fn build_entities_fails_open_on_neighborhood_error() {
        let graph = FailingGraphDB::new();
        let hits = vec![entity_hit(json!({"id": "entity-1", "name": "Alice"}))];
        let (entities, _) = build(&graph, &hits, 5, None).await;
        assert_eq!(
            entities,
            vec![EntityResult {
                dataset_ids: vec![],
                id: "entity-1".to_string(),
                name: "Alice".to_string(),
                description: None,
                entity_type: None,
                covered_edge_type_ids: vec![],
                edges: vec![],
            }]
        );
    }

    #[tokio::test]
    async fn build_entities_returns_empty_for_no_hits() {
        let graph = MockGraphDB::new();
        let (entities, _) = build(&graph, &[], 5, None).await;
        assert!(entities.is_empty());
    }

    #[tokio::test]
    async fn scored_edges_sort_nearest_first_then_unscored_in_graph_order() {
        // Alice has four edges. Two are scored, nearest first being the
        // REVERSE of graph insertion order: "works_at" is inserted first but
        // its end is farther. Two are unscored (their ends have no stored
        // vector) and keep insertion order (stable sort).
        let works_at = "Alice works at Acme";
        let knows = "Alice knows Bob";
        let met = "Alice met Carol";
        let saw = "Alice saw Dave";
        let (alice, acme, bob, carol, dave) = (
            Uuid::from_u128(1),
            Uuid::from_u128(2),
            Uuid::from_u128(3),
            Uuid::from_u128(4),
            Uuid::from_u128(5),
        );

        let graph = MockGraphDB::new();
        for (id, name) in [
            (alice, "Alice"),
            (acme, "Acme"),
            (bob, "Bob"),
            (carol, "Carol"),
            (dave, "Dave"),
        ] {
            add_typed_node(&graph, id, name, "Entity").await;
        }
        let alice_id = alice.to_string();
        add_edge(
            &graph,
            &alice_id,
            &acme.to_string(),
            "works_at",
            Some(works_at),
        )
        .await;
        add_edge(&graph, &alice_id, &bob.to_string(), "knows", Some(knows)).await;
        add_edge(&graph, &alice_id, &carol.to_string(), "met", Some(met)).await;
        add_edge(&graph, &alice_id, &dave.to_string(), "saw", Some(saw)).await;
        let vectors =
            stored_vectors(&[("Entity", "name", acme, 0.6), ("Entity", "name", bob, 0.2)]).await;
        // An unscored hit: each scored edge takes its other end's distance.
        let hits = vec![scored_hit(alice, "Alice", None)];

        let (entities, _) = build_ranked(&graph, &vectors, &hits, 5, None, "").await;
        assert_eq!(bullet_texts(&entities[0]), [knows, works_at, met, saw]);
    }

    #[test]
    fn is_type_edge_is_decided_by_the_relationship_alone() {
        // (a) Text reading " is a " no longer makes a type edge — with no
        // relationship, or with a non-type one (Python pins both).
        assert!(!is_type_edge(&type_edge_bullet(None, "Alice is a person")));
        assert!(!is_type_edge(&type_edge_bullet(
            Some("subsidiary_of"),
            "Acme is a subsidiary of Globex."
        )));
        // (b) A dash/upper "IS-A" relationship normalizes to "is a".
        assert!(is_type_edge(&type_edge_bullet(Some("IS-A"), "")));
        // (c) A non-type relationship whose text lacks " is a ".
        assert!(!is_type_edge(&type_edge_bullet(
            Some("plays"),
            "Alice plays tennis"
        )));
        // (d) An `is_a_*` relationship is not `is_a`.
        assert!(!is_type_edge(&type_edge_bullet(
            Some("is_a_member_of"),
            "Alice is a member of Club."
        )));
    }

    #[tokio::test]
    async fn an_is_a_member_of_edge_does_not_evict_a_query_ranked_edge() {
        // With no edge_text the fallback renders "Alice is a member of Club.",
        // which reads " is a ". It must stay unpinned, below the scored edge.
        let ranked_bullet = "Alice works at Acme.";
        let (alice, club, acme) = (Uuid::from_u128(1), Uuid::from_u128(2), Uuid::from_u128(3));
        let graph = MockGraphDB::new();
        add_typed_node(&graph, alice, "Alice", "Entity").await;
        add_typed_node(&graph, club, "Club", "Entity").await;
        add_typed_node(&graph, acme, "Acme", "Entity").await;
        add_edge(
            &graph,
            &alice.to_string(),
            &club.to_string(),
            "is_a_member_of",
            None,
        )
        .await;
        add_edge(
            &graph,
            &alice.to_string(),
            &acme.to_string(),
            "works_at",
            Some(ranked_bullet),
        )
        .await;
        let vectors = stored_vectors(&[("Entity", "name", acme, 0.2)]).await;
        let hits = vec![scored_hit(alice, "Alice", None)];

        let (entities, _) = build_ranked(&graph, &vectors, &hits, 1, None, "").await;
        assert_eq!(bullet_texts(&entities[0]), [ranked_bullet]);
    }

    #[tokio::test]
    async fn neighbor_to_neighbor_edge_is_a_fact_candidate_not_a_bullet() {
        // entity-1 is the only seed. One edge connects two of its neighbours
        // (n-a -> n-b) and never touches the seed: no entity lists it, so it
        // is no bullet, but it is a related-fact candidate (Python's
        // `between_neighbours`).
        let graph = MockGraphDB::new();
        add_node(&graph, "entity-1", "Entity1").await;
        add_node(&graph, "n-a", "NA").await;
        add_node(&graph, "n-b", "NB").await;
        add_edge(&graph, "n-a", "n-b", "REL", Some("NA relates to NB.")).await;
        add_edge(&graph, "entity-1", "n-a", "REL2", None).await;
        add_edge(&graph, "entity-1", "n-b", "REL3", None).await;
        let hits = vec![entity_hit(json!({"id": "entity-1", "name": "Entity1"}))];
        let (entities, facts) = build(&graph, &hits, 5, None).await;

        assert_eq!(
            bullet_texts(&entities[0]),
            ["Entity1 rel2 NA.", "Entity1 rel3 NB."]
        );
        assert!(
            fact_texts(&facts).contains(&"NA relates to NB."),
            "{facts:?}"
        );
    }

    /// An edge between two neighbours the kept connections no longer reach
    /// (a scoped search dropped one end) is no fact candidate either.
    #[tokio::test]
    async fn a_neighbour_edge_outside_the_scope_is_no_fact_candidate() {
        let graph = MockGraphDB::new();
        add_node(&graph, "entity-1", "Entity1").await;
        graph
            .add_node_raw(json!({"id": "n-a", "name": "NA", "belongs_to_set": ["keep"]}))
            .await
            .unwrap();
        graph
            .add_node_raw(json!({"id": "n-b", "name": "NB", "belongs_to_set": ["drop"]}))
            .await
            .unwrap();
        add_edge(&graph, "n-a", "n-b", "REL", Some("NA relates to NB.")).await;
        add_edge(&graph, "entity-1", "n-a", "REL2", Some("Entity1 knows NA.")).await;
        add_edge(&graph, "entity-1", "n-b", "REL3", Some("Entity1 knows NB.")).await;
        let hits = vec![entity_hit(json!({"id": "entity-1", "name": "Entity1"}))];
        let keep = vec!["keep".to_string()];

        let (_, facts) = build(&graph, &hits, 5, Some(&keep)).await;
        assert_eq!(fact_texts(&facts), ["Entity1 knows NA."]);
    }

    #[tokio::test]
    async fn build_entities_skips_neighborhood_when_no_ids() {
        // The only hit has no id (payload lacks "id", SearchItem.id is None), so
        // result_id is None and entity.id is empty. build_entities must return the
        // bare entity WITHOUT ever awaiting get_neighborhood (which panics here).
        let graph = PanicOnNeighborhoodGraphDB::new();
        let hits = vec![entity_hit(json!({"name": "X"}))];
        let (entities, _) = build(&graph, &hits, 5, None).await;
        assert_eq!(entities.len(), 1);
        assert_eq!(entities[0].name, "X");
        assert!(entities[0].edges.is_empty());
    }

    #[test]
    fn format_entities_renders_minimal_blocks() {
        // No optional fields -> header only.
        let minimal = EntityResult {
            dataset_ids: vec![],
            id: "entity-1".to_string(),
            name: "Entity".to_string(),
            description: None,
            entity_type: None,
            covered_edge_type_ids: vec![],
            edges: vec![],
        };
        assert_eq!(
            format_entities(&[minimal]),
            format!("{ENTITIES_SECTION_HEADER}\n### Entity")
        );

        // IndexSchema type is suppressed from the header.
        let index_schema = EntityResult {
            dataset_ids: vec![],
            id: "entity-1".to_string(),
            name: "lisbon office logistics intelligence project".to_string(),
            description: None,
            entity_type: Some("IndexSchema".to_string()),
            covered_edge_type_ids: vec![],
            edges: vec![],
        };
        assert_eq!(
            format_entities(&[index_schema]),
            format!("{ENTITIES_SECTION_HEADER}\n### lisbon office logistics intelligence project")
        );

        // Domain type + a description + an edge bullet.
        let full = EntityResult {
            dataset_ids: vec![],
            id: "entity-1".to_string(),
            name: "Alice".to_string(),
            description: Some("An engineer.".to_string()),
            entity_type: Some("Person".to_string()),
            covered_edge_type_ids: vec![],
            edges: vec![EdgeBullet {
                text: "Alice works at Acme.".to_string(),
                source: Some("Alice".to_string()),
                target: Some("Acme".to_string()),
                source_id: Some("alice-id".to_string()),
                relationship: Some("works_at".to_string()),
                target_id: Some("acme-id".to_string()),
                edge_type_id: None,
                edge_object_id: None,
            }],
        };
        assert_eq!(
            format_entities(&[full]),
            format!(
                "{ENTITIES_SECTION_HEADER}\n### Alice (Person)\nAn engineer.\n- Alice works at Acme."
            )
        );

        // A blank-name entity yields no block, so the whole section is empty.
        let blank = EntityResult {
            dataset_ids: vec![],
            id: String::new(),
            name: "   ".to_string(),
            description: None,
            entity_type: None,
            covered_edge_type_ids: vec![],
            edges: vec![],
        };
        assert_eq!(format_entities(&[blank]), "");
    }
}

#[cfg(test)]
#[path = "entities_hub_tests.rs"]
mod hub_tests;
