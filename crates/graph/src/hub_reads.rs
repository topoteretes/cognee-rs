//! The reads hybrid search bounds a hub with: an entity with more relations
//! than its threshold is not read whole (SDK-2075, Python SDK-1819).
//!
//! [`GraphDBTrait::count_relations`] finds the hubs,
//! [`GraphDBTrait::get_neighborhood_by_edge_types`] reads their type edges and
//! [`GraphDBTrait::get_edges_between`] their relations to the nodes nearest a
//! question. The defaults here are built from the reads every backend has
//! (`get_incident_edges`, `get_neighborhood`), so their cost grows with a
//! hub's edges, and a backend that keeps them reads a hub in full about three
//! times per search: a backend whose graphs can hold hubs should override all
//! three. Ladybug and pgGraph override them to stop counting at the limit and
//! so that a hub's own edges are never read whole: Ladybug reads
//! `get_edges_between` from the nodes of `other_ids` (as Python's Ladybug
//! adapter does), pgGraph from both sets through the edge primary key. The
//! type read still scans the hub's adjacency inside the engine on Ladybug,
//! returning only the matching rows (Python's adapter scans it too). The
//! shared contract
//! cases (`test_count_relations_matches_default`,
//! `test_get_edges_between_matches_default`,
//! `test_get_neighborhood_by_edge_types_matches_default`) check that each
//! override returns what its default does.

use std::collections::{HashMap, HashSet};

use crate::{EdgeData, GraphDBResult, GraphDBTrait, GraphNode};

/// The trait default of [`GraphDBTrait::count_relations`]: each distinct id's
/// incident edges ([`GraphDBTrait::get_incident_edges`], each edge once, a
/// self-loop included) counted and cut to `at_most`. An id that is not in
/// the graph counts 0. Python's `GraphDBInterface.count_relations` default.
pub async fn default_count_relations<G: GraphDBTrait + ?Sized>(
    db: &G,
    node_ids: &[String],
    at_most: usize,
) -> GraphDBResult<HashMap<String, usize>> {
    let mut counts = HashMap::new();
    for node_id in node_ids {
        if counts.contains_key(node_id) {
            continue;
        }
        let edges = db.get_incident_edges(std::slice::from_ref(node_id)).await?;
        counts.insert(node_id.clone(), edges.len().min(at_most));
    }
    Ok(counts)
}

/// The trait default of [`GraphDBTrait::get_edges_between`]: the one-hop
/// neighbourhood of `node_ids` ([`GraphDBTrait::get_neighborhood`]) cut to the
/// edges with one end in each set, either way round, and the nodes at their
/// ends. Python's `GraphDBInterface.get_edges_between` default.
pub async fn default_edges_between<G: GraphDBTrait + ?Sized>(
    db: &G,
    node_ids: &[String],
    other_ids: &[String],
) -> GraphDBResult<(Vec<GraphNode>, Vec<EdgeData>)> {
    if node_ids.is_empty() || other_ids.is_empty() {
        return Ok((vec![], vec![]));
    }
    let (nodes, edges) = db.get_neighborhood(node_ids, 1).await?;
    let (kept, ends) = edges_between(edges, node_ids, other_ids);
    let nodes = nodes
        .into_iter()
        .filter(|(id, _)| ends.contains(id))
        .collect();
    Ok((nodes, kept))
}

/// The edges of `edges` with one end in `node_ids` and the other in
/// `other_ids`, either way round, and the ids at their ends.
pub(crate) fn edges_between(
    edges: Vec<EdgeData>,
    node_ids: &[String],
    other_ids: &[String],
) -> (Vec<EdgeData>, HashSet<String>) {
    let first: HashSet<&str> = node_ids.iter().map(String::as_str).collect();
    let second: HashSet<&str> = other_ids.iter().map(String::as_str).collect();
    let kept: Vec<EdgeData> = edges
        .into_iter()
        .filter(|(source, target, _, _)| {
            (first.contains(source.as_str()) && second.contains(target.as_str()))
                || (first.contains(target.as_str()) && second.contains(source.as_str()))
        })
        .collect();
    let ends = kept
        .iter()
        .flat_map(|(source, target, _, _)| [source.clone(), target.clone()])
        .collect();
    (kept, ends)
}

/// The trait default of [`GraphDBTrait::get_neighborhood_by_edge_types`]: the
/// seeds and the nodes one edge of `edge_types` away from one, read from the
/// seeds' incident edges ([`GraphDBTrait::get_incident_edges`]), then every
/// stored edge between two of them ([`GraphDBTrait::get_neighborhood`] at
/// depth 0). No `edge_types` is no filter: the whole one-hop neighbourhood.
pub async fn default_neighborhood_by_edge_types<G: GraphDBTrait + ?Sized>(
    db: &G,
    node_ids: &[String],
    edge_types: &[String],
) -> GraphDBResult<(Vec<GraphNode>, Vec<EdgeData>)> {
    if node_ids.is_empty() {
        return Ok((vec![], vec![]));
    }
    if edge_types.is_empty() {
        return db.get_neighborhood(node_ids, 1).await;
    }
    let seeds: HashSet<&str> = node_ids.iter().map(String::as_str).collect();
    let wanted: HashSet<&str> = edge_types.iter().map(String::as_str).collect();
    let mut reached: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for id in node_ids {
        if seen.insert(id.clone()) {
            reached.push(id.clone());
        }
    }
    for (source, target, relationship, _) in db.get_incident_edges(node_ids).await? {
        if !wanted.contains(relationship.as_str()) {
            continue;
        }
        for end in [source, target] {
            if !seeds.contains(end.as_str()) && seen.insert(end.clone()) {
                reached.push(end);
            }
        }
    }
    db.get_neighborhood(&reached, 0).await
}
