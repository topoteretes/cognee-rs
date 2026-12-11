//! Nodes of one type with exactly one incident edge: the read behind
//! [`GraphDBTrait::get_degree_one_nodes`], which the Hard delete sweep runs
//! for `Entity` and `EntityType` (`sweep_orphan_nodes` in `cognee-delete`).
//!
//! The default here reads the whole graph. Ladybug and pgGraph override it
//! with a query that probes only the edges of the candidates (SDK-2018); the
//! shared contract case `test_get_degree_one_nodes_matches_default` checks
//! that each override returns what this default does.

use std::collections::HashMap;

use crate::{GraphDBResult, GraphDBTrait, GraphNode};

/// The trait default of [`GraphDBTrait::get_degree_one_nodes`]: reads the
/// whole graph through [`GraphDBTrait::get_graph_data`] and keeps the nodes
/// whose `type` is `node_type` and that are an endpoint of exactly one edge.
///
/// Degree counts both directions, and a self-loop counts twice (it is the
/// source and the target of one edge), so a node whose only edge is a
/// self-loop has degree two. O(graph) in memory.
pub async fn default_degree_one_nodes<G: GraphDBTrait + ?Sized>(
    db: &G,
    node_type: &str,
) -> GraphDBResult<Vec<GraphNode>> {
    let (nodes, edges) = db.get_graph_data().await?;

    let mut degree: HashMap<String, usize> = HashMap::new();
    for (src, tgt, _, _) in &edges {
        *degree.entry(src.clone()).or_default() += 1;
        *degree.entry(tgt.clone()).or_default() += 1;
    }

    Ok(nodes
        .into_iter()
        .filter(|(id, props)| {
            let type_matches = props
                .get("type")
                .and_then(|v| v.as_str())
                .is_some_and(|t| t == node_type);
            type_matches && degree.get(id).copied().unwrap_or(0) == 1
        })
        .collect())
}
