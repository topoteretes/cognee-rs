#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code — panics are acceptable failures"
)]
//! Shared GraphDBTrait contract tests.
//!
//! Each function exercises one aspect of the [`GraphDBTrait`] and can be called
//! with *any* backend (Ladybug, PostgreSQL, Mock, …). Backend-specific
//! integration tests construct their adapter and call these helpers.

use cognee_graph::{EdgeData, EdgeObjectMatch, GraphDBTrait, GraphDBTraitExt, NodeTruthState};
use cognee_utils::id_generation::generate_edge_object_id;
use serde::Serialize;
use serde_json::json;
use std::borrow::Cow;
use std::collections::HashMap;

/// Simple test node.
#[derive(Debug, Clone, Serialize)]
struct TestNode {
    id: String,
    name: String,
    #[serde(rename = "type")]
    node_type: String,
    value: i32,
}

impl TestNode {
    fn new(id: &str, name: &str, node_type: &str, value: i32) -> Self {
        Self {
            id: id.to_string(),
            name: name.to_string(),
            node_type: node_type.to_string(),
            value,
        }
    }
}

// -- initialisation ----------------------------------------------------------

pub async fn test_initialize_is_empty(db: &dyn GraphDBTrait) {
    db.delete_graph().await.unwrap();
    db.initialize().await.unwrap();
    assert!(db.is_empty().await.unwrap());
}

// -- node CRUD ---------------------------------------------------------------

pub async fn test_add_and_get_node(db: &dyn GraphDBTrait) {
    db.delete_graph().await.unwrap();

    let node = TestNode::new("n1", "Alice", "Person", 42);
    db.add_node(&node).await.unwrap();

    let fetched = db.get_node("n1").await.unwrap().expect("node should exist");
    assert_eq!(fetched.get("id").unwrap().as_str().unwrap(), "n1");
    assert_eq!(fetched.get("name").unwrap().as_str().unwrap(), "Alice");
    assert_eq!(fetched.get("value").unwrap().as_i64().unwrap(), 42);
}

pub async fn test_add_nodes_batch(db: &dyn GraphDBTrait) {
    db.delete_graph().await.unwrap();

    let nodes: Vec<TestNode> = (0..10)
        .map(|i| TestNode::new(&format!("b{i}"), &format!("Node{i}"), "Item", i))
        .collect();
    let refs: Vec<&TestNode> = nodes.iter().collect();
    db.add_nodes(&refs).await.unwrap();

    for i in 0..10 {
        assert!(
            db.has_node(&format!("b{i}")).await.unwrap(),
            "node b{i} should exist"
        );
    }
}

pub async fn test_has_node(db: &dyn GraphDBTrait) {
    db.delete_graph().await.unwrap();

    let node = TestNode::new("exists", "E", "T", 1);
    db.add_node(&node).await.unwrap();

    assert!(db.has_node("exists").await.unwrap());
    assert!(!db.has_node("ghost").await.unwrap());
}

pub async fn test_get_nodes_batch(db: &dyn GraphDBTrait) {
    db.delete_graph().await.unwrap();

    let n1 = TestNode::new("m1", "A", "T", 1);
    let n2 = TestNode::new("m2", "B", "T", 2);
    let n3 = TestNode::new("m3", "C", "T", 3);
    db.add_nodes(&[&n1, &n2, &n3]).await.unwrap();

    let fetched = db.get_nodes(&["m1".into(), "m3".into()]).await.unwrap();
    assert_eq!(fetched.len(), 2);

    let ids: Vec<&str> = fetched
        .iter()
        .filter_map(|n| n.get("id")?.as_str())
        .collect();
    assert!(ids.contains(&"m1"));
    assert!(ids.contains(&"m3"));
}

pub async fn test_delete_node(db: &dyn GraphDBTrait) {
    db.delete_graph().await.unwrap();

    let node = TestNode::new("del1", "D", "T", 0);
    db.add_node(&node).await.unwrap();
    assert!(db.has_node("del1").await.unwrap());

    db.delete_node("del1").await.unwrap();
    assert!(!db.has_node("del1").await.unwrap());
}

pub async fn test_delete_nodes_batch(db: &dyn GraphDBTrait) {
    db.delete_graph().await.unwrap();

    let n1 = TestNode::new("d1", "A", "T", 0);
    let n2 = TestNode::new("d2", "B", "T", 0);
    let n3 = TestNode::new("d3", "C", "T", 0);
    db.add_nodes(&[&n1, &n2, &n3]).await.unwrap();

    db.delete_nodes(&["d1".into(), "d3".into()]).await.unwrap();
    assert!(!db.has_node("d1").await.unwrap());
    assert!(db.has_node("d2").await.unwrap());
    assert!(!db.has_node("d3").await.unwrap());
}

pub async fn test_node_upsert_same_id(db: &dyn GraphDBTrait) {
    db.delete_graph().await.unwrap();

    let original = TestNode::new("u1", "Original", "Person", 10);
    let replacement = TestNode::new("u1", "Updated", "Person", 20);

    db.add_node(&original).await.unwrap();
    db.add_node(&replacement).await.unwrap();

    let fetched = db.get_node("u1").await.unwrap().expect("node should exist");
    assert_eq!(fetched.get("name").unwrap().as_str().unwrap(), "Updated");
    assert_eq!(fetched.get("value").unwrap().as_i64().unwrap(), 20);

    let metrics = db.get_graph_metrics(false).await.unwrap();
    assert_eq!(metrics.get("node_count").unwrap().as_i64().unwrap(), 1);
}

/// One id repeated inside a single batch write must behave like the same
/// writes issued one by one (last wins) and touch no other node. Ladybug's
/// batched `UNWIND … MERGE` used to stamp the repeated row's type onto an
/// unrelated existing node — default cognify writes one EntityType per entity,
/// so two entities of one type turned a third into an EntityType.
pub async fn test_add_nodes_repeated_id_in_one_batch(db: &dyn GraphDBTrait) {
    db.delete_graph().await.unwrap();

    let entities: Vec<TestNode> = (0..3)
        .map(|i| TestNode::new(&format!("rn_e{i}"), &format!("Entity {i}"), "Entity", i))
        .collect();
    db.add_nodes(&entities.iter().collect::<Vec<_>>())
        .await
        .unwrap();

    let person = TestNode::new("rn_t1", "person", "EntityType", 0);
    let timestamp = TestNode::new("rn_t2", "timestamp", "EntityType", 0);
    let person_again = TestNode::new("rn_t1", "person (last)", "EntityType", 1);
    db.add_nodes(&[&person, &timestamp, &person_again])
        .await
        .unwrap();

    // Every node, not just the entities' type: the corruption also moved the
    // repeated row's name and properties, and it could land on rn_t2 (already
    // an EntityType) without changing any type at all.
    let (nodes, _) = db.get_graph_data().await.unwrap();
    assert_eq!(
        nodes.len(),
        5,
        "{:?}",
        nodes.iter().map(|n| &n.0).collect::<Vec<_>>()
    );
    let expected: HashMap<String, (&str, String, i64)> = (0..3)
        .map(|i| {
            (
                format!("rn_e{i}"),
                ("Entity", format!("Entity {i}"), i64::from(i)),
            )
        })
        .chain([
            (
                "rn_t1".to_string(),
                ("EntityType", "person (last)".to_string(), 1),
            ),
            (
                "rn_t2".to_string(),
                ("EntityType", "timestamp".to_string(), 0),
            ),
        ])
        .collect();
    for (id, props) in &nodes {
        let (node_type, name, value) = expected
            .get(id)
            .unwrap_or_else(|| panic!("unexpected node {id}: {props:?}"));
        assert_eq!(
            props.get("type").and_then(|v| v.as_str()),
            Some(*node_type),
            "{id}: {props:?}"
        );
        assert_eq!(
            props.get("name").and_then(|v| v.as_str()),
            Some(name.as_str()),
            "{id}: {props:?}"
        );
        assert_eq!(
            props.get("value").and_then(|v| v.as_i64()),
            Some(*value),
            "{id}: {props:?}"
        );
    }
}

/// An edge repeated inside a single batch write is one edge, last properties
/// winning — and the write succeeds. Ladybug aborted the whole batch with an
/// engine assertion (`KU_UNREACHABLE`).
pub async fn test_add_edges_repeated_key_in_one_batch(db: &dyn GraphDBTrait) {
    db.delete_graph().await.unwrap();

    let nodes: Vec<TestNode> = (0..4)
        .map(|i| TestNode::new(&format!("re_{i}"), &format!("N{i}"), "T", i))
        .collect();
    db.add_nodes(&nodes.iter().collect::<Vec<_>>())
        .await
        .unwrap();
    let text = |t: &str| HashMap::from([(Cow::Borrowed("edge_text"), json!(t))]);
    db.add_edges(&[
        ("re_0".into(), "re_1".into(), "r".into(), text("a")),
        ("re_2".into(), "re_3".into(), "s".into(), text("b")),
    ])
    .await
    .unwrap();
    db.add_edges(&[
        ("re_0".into(), "re_2".into(), "x".into(), text("first")),
        ("re_1".into(), "re_3".into(), "y".into(), text("d")),
        ("re_0".into(), "re_2".into(), "x".into(), text("last")),
    ])
    .await
    .unwrap();

    let (_, edges) = db.get_graph_data().await.unwrap();
    let mut got: Vec<String> = edges
        .iter()
        .map(|(s, t, r, p)| {
            format!(
                "{s}-{r}->{t}:{}",
                p.get("edge_text").and_then(|v| v.as_str()).unwrap_or("")
            )
        })
        .collect();
    got.sort();
    assert_eq!(
        got,
        vec![
            "re_0-r->re_1:a",
            "re_0-x->re_2:last",
            "re_1-y->re_3:d",
            "re_2-s->re_3:b"
        ]
    );
}

// -- edge CRUD ---------------------------------------------------------------

pub async fn test_add_and_has_edge(db: &dyn GraphDBTrait) {
    db.delete_graph().await.unwrap();

    let a = TestNode::new("ea", "A", "T", 0);
    let b = TestNode::new("eb", "B", "T", 0);
    db.add_nodes(&[&a, &b]).await.unwrap();

    db.add_edge("ea", "eb", "knows", None).await.unwrap();
    assert!(db.has_edge("ea", "eb", "knows").await.unwrap());
    assert!(!db.has_edge("eb", "ea", "knows").await.unwrap());
    assert!(!db.has_edge("ea", "eb", "other").await.unwrap());
}

pub async fn test_add_edges_batch(db: &dyn GraphDBTrait) {
    db.delete_graph().await.unwrap();

    let a = TestNode::new("ba", "A", "T", 0);
    let b = TestNode::new("bb", "B", "T", 0);
    let c = TestNode::new("bc", "C", "T", 0);
    db.add_nodes(&[&a, &b, &c]).await.unwrap();

    let edges: Vec<EdgeData> = vec![
        ("ba".into(), "bb".into(), "r1".into(), HashMap::new()),
        ("bb".into(), "bc".into(), "r2".into(), HashMap::new()),
    ];
    db.add_edges(&edges).await.unwrap();

    assert!(db.has_edge("ba", "bb", "r1").await.unwrap());
    assert!(db.has_edge("bb", "bc", "r2").await.unwrap());
}

pub async fn test_has_edges(db: &dyn GraphDBTrait) {
    db.delete_graph().await.unwrap();

    let a = TestNode::new("ha", "A", "T", 0);
    let b = TestNode::new("hb", "B", "T", 0);
    db.add_nodes(&[&a, &b]).await.unwrap();
    db.add_edge("ha", "hb", "rel", None).await.unwrap();

    let candidates: Vec<EdgeData> = vec![
        ("ha".into(), "hb".into(), "rel".into(), HashMap::new()),
        ("ha".into(), "hb".into(), "nope".into(), HashMap::new()),
    ];
    let found = db.has_edges(&candidates).await.unwrap();
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].2, "rel");
}

/// `has_edges` matches a relationship label exactly, case and spacing
/// included (SDK-1694 O2). cognify now normalises labels (`born_in`) before
/// it asks, and a graph built earlier can still hold a raw label (`Born In`):
/// the two are different edges, so the normalised check must not claim the
/// raw edge, and the raw edge stays findable under its own label.
pub async fn test_has_edges_matches_labels_exactly(db: &dyn GraphDBTrait) {
    db.delete_graph().await.unwrap();

    let a = TestNode::new("la", "A", "T", 0);
    let b = TestNode::new("lb", "B", "T", 0);
    db.add_nodes(&[&a, &b]).await.unwrap();
    db.add_edge("la", "lb", "born_in", None).await.unwrap();
    db.add_edge("lb", "la", "Works At", None).await.unwrap();

    let probe = |source: &str, target: &str, label: &str| -> EdgeData {
        (source.into(), target.into(), label.into(), HashMap::new())
    };
    let candidates: Vec<EdgeData> = vec![
        probe("la", "lb", "born_in"),
        probe("la", "lb", "Born In"),
        probe("la", "lb", "born in"),
        probe("lb", "la", "Works At"),
        probe("lb", "la", "works_at"),
    ];
    let mut found: Vec<String> = db
        .has_edges(&candidates)
        .await
        .unwrap()
        .into_iter()
        .map(|(_, _, label, _)| label)
        .collect();
    found.sort_unstable();
    assert_eq!(found, ["Works At", "born_in"]);
}

/// `delete_edge_triples` removes exactly the named `(source, target,
/// relationship)` edges: the endpoints, the same pair under another name, the
/// reverse direction and unrelated edges all survive, and an unknown key is
/// ignored.
pub async fn test_delete_edge_triples(db: &dyn GraphDBTrait) {
    db.delete_graph().await.unwrap();

    let a = TestNode::new("da", "A", "T", 0);
    let b = TestNode::new("db", "B", "T", 0);
    let c = TestNode::new("dc", "C", "T", 0);
    db.add_nodes(&[&a, &b, &c]).await.unwrap();
    db.add_edge("da", "db", "calls", None).await.unwrap();
    db.add_edge("da", "db", "imports", None).await.unwrap();
    db.add_edge("db", "da", "calls", None).await.unwrap();
    db.add_edge("db", "dc", "uses", None).await.unwrap();

    db.delete_edge_triples(&[
        ("da".into(), "db".into(), "calls".into()),
        ("db".into(), "dc".into(), "uses".into()),
        ("dx".into(), "dy".into(), "calls".into()),
    ])
    .await
    .unwrap();

    assert!(!db.has_edge("da", "db", "calls").await.unwrap());
    assert!(!db.has_edge("db", "dc", "uses").await.unwrap());
    assert!(db.has_edge("da", "db", "imports").await.unwrap());
    assert!(db.has_edge("db", "da", "calls").await.unwrap());
    for id in ["da", "db", "dc"] {
        assert!(db.has_node(id).await.unwrap(), "{id} survives");
    }
    db.delete_edge_triples(&[]).await.unwrap();
}

/// Equivalence + property-preservation check for the batched `has_edges`.
///
/// Asserts the set-based `has_edges` returns exactly the same subset as calling
/// `has_edge` per candidate (the old per-edge behaviour) on a mixed present/absent
/// batch, and that each returned edge keeps the *input* candidate's properties
/// (not the differing properties stored in the DB) — proving the result is mapped
/// back onto the input rather than reconstructed from the query.
pub async fn test_has_edges_batch_equivalence(db: &dyn GraphDBTrait) {
    db.delete_graph().await.unwrap();

    let a = TestNode::new("ea", "A", "T", 0);
    let b = TestNode::new("eb", "B", "T", 0);
    db.add_nodes(&[&a, &b]).await.unwrap();

    // Store edges with specific properties in the DB.
    let mut stored_rel = HashMap::new();
    stored_rel.insert(Cow::Borrowed("weight"), json!(99));
    db.add_edge("ea", "eb", "rel", Some(stored_rel))
        .await
        .unwrap();

    let mut stored_rel2 = HashMap::new();
    stored_rel2.insert(Cow::Borrowed("since"), json!(1999));
    db.add_edge("eb", "ea", "rel2", Some(stored_rel2))
        .await
        .unwrap();

    // Candidates: two present (with *different* props than what's stored) and one absent.
    let mut cand_a_props = HashMap::new();
    cand_a_props.insert(Cow::Borrowed("weight"), json!(5));
    let mut cand_c_props = HashMap::new();
    cand_c_props.insert(Cow::Borrowed("since"), json!(2020));

    let candidates: Vec<EdgeData> = vec![
        ("ea".into(), "eb".into(), "rel".into(), cand_a_props.clone()), // present
        ("ea".into(), "eb".into(), "nope".into(), HashMap::new()),      // absent
        (
            "eb".into(),
            "ea".into(),
            "rel2".into(),
            cand_c_props.clone(),
        ), // present
    ];

    let found = db.has_edges(&candidates).await.unwrap();

    // Reference: the old per-edge behaviour.
    let mut expected = Vec::new();
    for c in &candidates {
        if db.has_edge(&c.0, &c.1, &c.2).await.unwrap() {
            expected.push((c.0.clone(), c.1.clone(), c.2.clone()));
        }
    }
    let found_keys: Vec<(String, String, String)> = found
        .iter()
        .map(|e| (e.0.clone(), e.1.clone(), e.2.clone()))
        .collect();
    assert_eq!(
        found_keys, expected,
        "batched has_edges must match per-edge has_edge results"
    );
    assert_eq!(found.len(), 2);

    // Properties must be the *input* candidate's, not the DB-stored ones.
    let a_found = found
        .iter()
        .find(|e| e.2 == "rel")
        .expect("present edge 'rel' should be returned");
    assert_eq!(a_found.3.get("weight").unwrap().as_i64().unwrap(), 5);

    let c_found = found
        .iter()
        .find(|e| e.2 == "rel2")
        .expect("present edge 'rel2' should be returned");
    assert_eq!(c_found.3.get("since").unwrap().as_i64().unwrap(), 2020);
}

pub async fn test_get_edges(db: &dyn GraphDBTrait) {
    db.delete_graph().await.unwrap();

    let a = TestNode::new("ge_a", "A", "T", 0);
    let b = TestNode::new("ge_b", "B", "T", 0);
    let c = TestNode::new("ge_c", "C", "T", 0);
    db.add_nodes(&[&a, &b, &c]).await.unwrap();

    db.add_edge("ge_a", "ge_b", "out", None).await.unwrap();
    db.add_edge("ge_c", "ge_a", "in", None).await.unwrap();

    let edges = db.get_edges("ge_a").await.unwrap();
    // Should see both the outgoing and incoming edge.
    assert_eq!(edges.len(), 2);
}

pub async fn test_edge_upsert_same_key(db: &dyn GraphDBTrait) {
    db.delete_graph().await.unwrap();

    let a = TestNode::new("uea", "A", "T", 0);
    let b = TestNode::new("ueb", "B", "T", 0);
    db.add_nodes(&[&a, &b]).await.unwrap();

    let mut original_props = HashMap::new();
    original_props.insert(Cow::Borrowed("since"), json!(2020));

    let mut replacement_props = HashMap::new();
    replacement_props.insert(Cow::Borrowed("since"), json!(2024));
    replacement_props.insert(Cow::Borrowed("strength"), json!("high"));

    db.add_edge("uea", "ueb", "knows", Some(original_props))
        .await
        .unwrap();
    db.add_edge("uea", "ueb", "knows", Some(replacement_props))
        .await
        .unwrap();

    let edges = db.get_edges("uea").await.unwrap();
    assert_eq!(edges.len(), 1);
    assert_eq!(edges[0].2, "knows");
    assert_eq!(edges[0].3.get("since").unwrap().as_i64().unwrap(), 2024);
    assert_eq!(
        edges[0].3.get("strength").unwrap().as_str().unwrap(),
        "high"
    );
}

// -- graph queries -----------------------------------------------------------

pub async fn test_get_neighbors(db: &dyn GraphDBTrait) {
    db.delete_graph().await.unwrap();

    let a = TestNode::new("na", "A", "T", 0);
    let b = TestNode::new("nb", "B", "T", 0);
    let c = TestNode::new("nc", "C", "T", 0);
    db.add_nodes(&[&a, &b, &c]).await.unwrap();

    db.add_edge("na", "nb", "r", None).await.unwrap();
    db.add_edge("nc", "na", "r", None).await.unwrap();

    let neighbors = db.get_neighbors("na").await.unwrap();
    let ids: Vec<&str> = neighbors
        .iter()
        .filter_map(|n| n.get("id")?.as_str())
        .collect();
    assert_eq!(ids.len(), 2);
    assert!(ids.contains(&"nb"));
    assert!(ids.contains(&"nc"));
}

pub async fn test_get_connections(db: &dyn GraphDBTrait) {
    db.delete_graph().await.unwrap();

    let a = TestNode::new("ca", "A", "T", 0);
    let b = TestNode::new("cb", "B", "T", 0);
    db.add_nodes(&[&a, &b]).await.unwrap();
    db.add_edge("ca", "cb", "linked", None).await.unwrap();

    let conns = db.get_connections("ca").await.unwrap();
    assert_eq!(conns.len(), 1);

    let (src, edge, tgt) = &conns[0];
    assert!(edge.get("relationship_name").is_some());

    // The queried node should appear in the connection.
    let src_id = src.get("id").unwrap().as_str().unwrap();
    let tgt_id = tgt.get("id").unwrap().as_str().unwrap();
    assert!(src_id == "ca" || tgt_id == "ca");
}

pub async fn test_get_graph_data(db: &dyn GraphDBTrait) {
    db.delete_graph().await.unwrap();

    let a = TestNode::new("ga", "A", "T", 0);
    let b = TestNode::new("gb", "B", "T", 0);
    db.add_nodes(&[&a, &b]).await.unwrap();
    db.add_edge("ga", "gb", "r", None).await.unwrap();

    let (nodes, edges) = db.get_graph_data().await.unwrap();
    assert_eq!(nodes.len(), 2);
    assert_eq!(edges.len(), 1);
}

/// `get_graph_data()` must hand back the `DataPoint`'s own epoch-ms
/// `created_at` / `updated_at`.
///
/// Python keeps both in the serialized `properties` payload (its `core_keys` /
/// popped-key set is only `{id, name, type}`) and merges that payload back on
/// read, which is what makes `preprocessor.py`'s `t_created` — and with it the
/// Memory tab's run timeline and its summary/chunk ordering — work on real data.
/// Rust used to strip them at the write boundary, so `t_created` could only ever
/// appear in hand-written fixtures and every timeline was synthetic.
///
/// This runs against a real backend on purpose: `MockGraphDB` echoes whatever
/// JSON it was handed, so it cannot observe the core-field/properties split that
/// dropped the value.
pub async fn test_get_graph_data_surfaces_created_at(db: &dyn GraphDBTrait) {
    db.delete_graph().await.unwrap();

    // `cognee_models::DataPoint` serializes both fields as epoch milliseconds.
    const CREATED_AT: i64 = 1_768_164_683_000;
    const UPDATED_AT: i64 = 1_768_164_684_500;

    db.add_node_raw(json!({
        "id": "ts1",
        "name": "Timestamped",
        "type": "DocumentChunk",
        "created_at": CREATED_AT,
        "updated_at": UPDATED_AT,
        "chunk_index": 0,
    }))
    .await
    .unwrap();

    let (nodes, _edges) = db.get_graph_data().await.unwrap();
    let (_, props) = nodes
        .iter()
        .find(|(id, _)| id == "ts1")
        .expect("ts1 returned by get_graph_data");

    assert_eq!(
        props.get("created_at").and_then(serde_json::Value::as_i64),
        Some(CREATED_AT),
        "get_graph_data must surface the epoch-ms created_at; got {:?}",
        props.get("created_at")
    );
    assert_eq!(
        props.get("updated_at").and_then(serde_json::Value::as_i64),
        Some(UPDATED_AT),
        "get_graph_data must surface the epoch-ms updated_at; got {:?}",
        props.get("updated_at")
    );
    // The ordinary property must be unaffected.
    assert_eq!(
        props.get("chunk_index").and_then(serde_json::Value::as_i64),
        Some(0)
    );

    // A node written without timestamps must not have any fabricated: the
    // preprocessor keys "does this node have a creation time?" off their absence.
    db.add_node_raw(json!({"id": "ts2", "name": "Legacy", "type": "DocumentChunk"}))
        .await
        .unwrap();
    let (nodes, _edges) = db.get_graph_data().await.unwrap();
    let (_, legacy) = nodes
        .iter()
        .find(|(id, _)| id == "ts2")
        .expect("ts2 returned by get_graph_data");
    assert!(
        legacy.get("created_at").is_none(),
        "created_at must not be invented for a node that carried none: {:?}",
        legacy.get("created_at")
    );
}

pub async fn test_get_graph_metrics(db: &dyn GraphDBTrait) {
    db.delete_graph().await.unwrap();

    let a = TestNode::new("ma", "A", "T", 0);
    let b = TestNode::new("mb", "B", "T", 0);
    db.add_nodes(&[&a, &b]).await.unwrap();
    db.add_edge("ma", "mb", "r", None).await.unwrap();

    let metrics = db.get_graph_metrics(false).await.unwrap();
    assert_eq!(metrics.get("node_count").unwrap().as_i64().unwrap(), 2);
    assert_eq!(metrics.get("edge_count").unwrap().as_i64().unwrap(), 1);
}

pub async fn test_get_filtered_graph_data(db: &dyn GraphDBTrait) {
    db.delete_graph().await.unwrap();

    let a = TestNode::new("fa", "A", "Person", 0);
    let b = TestNode::new("fb", "B", "Person", 0);
    let c = TestNode::new("fc", "C", "Animal", 0);
    db.add_nodes(&[&a, &b, &c]).await.unwrap();
    db.add_edge("fa", "fb", "r", None).await.unwrap();
    db.add_edge("fa", "fc", "r", None).await.unwrap();

    let mut filters = HashMap::new();
    filters.insert(Cow::Borrowed("type"), vec![json!("Person")]);

    let (nodes, edges) = db.get_filtered_graph_data(&filters).await.unwrap();
    assert_eq!(nodes.len(), 2, "only Person nodes should be returned");
    // Only edges between filtered nodes (fa->fb) should appear.
    assert_eq!(edges.len(), 1);
}

/// Node whose type-ish label sits in a *property* (`kind`) rather than in the
/// backend's `type` column — the case `get_filtered_graph_data` cannot express
/// and `get_candidate_nodes_by_label` exists for.
#[derive(Debug, Clone, Serialize)]
struct LabelledTestNode {
    id: String,
    name: String,
    #[serde(rename = "type")]
    node_type: String,
    kind: String,
}

/// Node carrying prose in a `text` property, like a real `DocumentChunk`. Its
/// body mentions the needle, but none of its *labels* do.
#[derive(Debug, Clone, Serialize)]
struct ProseTestNode {
    id: String,
    name: String,
    #[serde(rename = "type")]
    node_type: String,
    text: String,
}

pub async fn test_get_candidate_nodes_by_label(db: &dyn GraphDBTrait) {
    db.delete_graph().await.unwrap();

    let interaction = TestNode::new("cl_i", "Chat 1", "UserInteraction", 0);
    let noise = TestNode::new("cl_n", "Zulu", "Widget", 0);
    db.add_nodes(&[&interaction, &noise]).await.unwrap();
    db.add_node(&LabelledTestNode {
        id: "cl_r".to_string(),
        name: "Prefer explicit errors".to_string(),
        node_type: "Node".to_string(),
        kind: "CodingRule".to_string(),
    })
    .await
    .unwrap();
    db.add_node(&ProseTestNode {
        id: "cl_prose".to_string(),
        name: "Chunk 7".to_string(),
        node_type: "DocumentChunk".to_string(),
        text: "The coding rules below apply to every interaction with the agent.".to_string(),
    })
    .await
    .unwrap();
    db.add_edge("cl_i", "cl_n", "r", None).await.unwrap();

    // The contract is a *superset* of the exact predicate, so only membership
    // and the exclusion of a row with no trace of the needle are asserted.
    let ids = |nodes: Vec<(String, cognee_graph::NodeData)>| {
        let mut ids: Vec<String> = nodes.into_iter().map(|(id, _)| id).collect();
        ids.sort();
        ids
    };

    let interactions = ids(db
        .get_candidate_nodes_by_label("interaction")
        .await
        .unwrap());
    assert!(
        interactions.contains(&"cl_i".to_string()),
        "a node whose `type` column carries the label must be a candidate: {interactions:?}"
    );
    assert!(
        !interactions.contains(&"cl_n".to_string()),
        "an unrelated node must not be returned: {interactions:?}"
    );

    // `kind` lives inside the serialised properties, which is the half a
    // column-only filter would miss.
    let rules = ids(db.get_candidate_nodes_by_label("rule").await.unwrap());
    assert!(
        rules.contains(&"cl_r".to_string()),
        "a node whose label sits in a property must be a candidate: {rules:?}"
    );
    assert!(
        !rules.contains(&"cl_n".to_string()),
        "an unrelated node must not be returned: {rules:?}"
    );

    // The needle is an ordinary English word, so a filter that matches the whole
    // serialised property blob sweeps in every chunk of prose that happens to
    // use it. On a large corpus that is thousands of full-text rows fetched for
    // the caller's post-filter to discard — which is the cost this method exists
    // to avoid, so it is part of the contract, not an implementation detail.
    assert!(
        !rules.contains(&"cl_prose".to_string()),
        "a node that merely mentions the needle in its text must not be a \
         candidate — the filter is on labels, not on content: {rules:?}"
    );
    assert!(
        !ids(db
            .get_candidate_nodes_by_label("interaction")
            .await
            .unwrap())
        .contains(&"cl_prose".to_string()),
        "likewise for the interaction needle"
    );

    // The needle's case is normalised by the implementation, not required of the
    // caller: `PgGraphAdapter` lowercases it for its SQL, so a mixed-case needle
    // used to return rows there and an empty vec from Ladybug.
    assert_eq!(
        ids(db
            .get_candidate_nodes_by_label("InterAction")
            .await
            .unwrap()),
        interactions,
        "a mixed-case needle must behave exactly like its lowercase form"
    );
}

pub async fn test_get_nodeset_subgraph_or(db: &dyn GraphDBTrait) {
    db.delete_graph().await.unwrap();

    let a = TestNode::new("sa", "Alice", "Person", 0);
    let b = TestNode::new("sb", "Bob", "Person", 0);
    let c = TestNode::new("sc", "Carol", "Person", 0);
    let d = TestNode::new("sd", "Dave", "Org", 0);
    db.add_nodes(&[&a, &b, &c, &d]).await.unwrap();
    db.add_edge("sa", "sc", "knows", None).await.unwrap();
    db.add_edge("sb", "sd", "works_at", None).await.unwrap();

    let (nodes, _edges) = db
        .get_nodeset_subgraph("Person", &["Alice".into(), "Bob".into()], "OR")
        .await
        .unwrap();

    let ids: Vec<&str> = nodes.iter().map(|(id, _)| id.as_str()).collect();
    // Primary (sa, sb) + OR-neighbors (sc, sd).
    assert!(ids.contains(&"sa"));
    assert!(ids.contains(&"sb"));
    assert!(ids.contains(&"sc"));
    assert!(ids.contains(&"sd"));
}

pub async fn test_get_nodeset_subgraph_and(db: &dyn GraphDBTrait) {
    db.delete_graph().await.unwrap();

    let a = TestNode::new("aa", "Alice", "Person", 0);
    let b = TestNode::new("ab", "Bob", "Person", 0);
    let shared = TestNode::new("as", "Shared", "Org", 0);
    let only_a = TestNode::new("ao", "OnlyA", "Org", 0);
    db.add_nodes(&[&a, &b, &shared, &only_a]).await.unwrap();
    db.add_edge("aa", "as", "member", None).await.unwrap();
    db.add_edge("ab", "as", "member", None).await.unwrap();
    db.add_edge("aa", "ao", "member", None).await.unwrap();

    let (nodes, _edges) = db
        .get_nodeset_subgraph("Person", &["Alice".into(), "Bob".into()], "AND")
        .await
        .unwrap();

    let ids: Vec<&str> = nodes.iter().map(|(id, _)| id.as_str()).collect();
    // Primary (aa, ab) + AND-neighbor (as only, since ao is connected only to aa).
    assert!(ids.contains(&"aa"));
    assert!(ids.contains(&"ab"));
    assert!(ids.contains(&"as"));
    assert!(
        !ids.contains(&"ao"),
        "OnlyA should be excluded — not connected to all primary nodes"
    );
}

pub async fn test_get_id_filtered_graph_data(db: &dyn GraphDBTrait) {
    db.delete_graph().await.unwrap();

    let a = TestNode::new("ia", "A", "T", 0);
    let b = TestNode::new("ib", "B", "T", 0);
    let c = TestNode::new("ic", "C", "T", 0);
    db.add_nodes(&[&a, &b, &c]).await.unwrap();
    db.add_edge("ia", "ib", "r", None).await.unwrap();
    db.add_edge("ia", "ic", "r", None).await.unwrap();

    let (nodes, edges) = db
        .get_id_filtered_graph_data(&["ia".into(), "ib".into()])
        .await
        .unwrap();
    assert_eq!(nodes.len(), 2);
    // Only edges between the selected set (ia->ib).
    assert_eq!(edges.len(), 1);
}

pub async fn test_delete_graph(db: &dyn GraphDBTrait) {
    db.delete_graph().await.unwrap();

    let a = TestNode::new("dg1", "A", "T", 0);
    db.add_node(&a).await.unwrap();
    assert!(!db.is_empty().await.unwrap());

    db.delete_graph().await.unwrap();
    assert!(db.is_empty().await.unwrap());
}

pub async fn test_node_delete_cascades_edges(db: &dyn GraphDBTrait) {
    db.delete_graph().await.unwrap();

    let a = TestNode::new("cas_a", "A", "T", 0);
    let b = TestNode::new("cas_b", "B", "T", 0);
    db.add_nodes(&[&a, &b]).await.unwrap();
    db.add_edge("cas_a", "cas_b", "r", None).await.unwrap();

    db.delete_node("cas_a").await.unwrap();
    assert!(!db.has_edge("cas_a", "cas_b", "r").await.unwrap());
}

pub async fn test_properties_json_round_trip(db: &dyn GraphDBTrait) {
    db.delete_graph().await.unwrap();

    let node = json!({
        "id": "jp1",
        "name": "JsonNode",
        "type": "Test",
        "score": 1.234,
        "tags": ["a", "b"],
        "nested": { "x": 1 }
    });
    db.add_node_raw(node).await.unwrap();

    let fetched = db.get_node("jp1").await.unwrap().unwrap();
    assert_eq!(fetched.get("score").unwrap().as_f64().unwrap(), 1.234);
    assert_eq!(fetched.get("tags").unwrap().as_array().unwrap().len(), 2);
    assert_eq!(
        fetched
            .get("nested")
            .unwrap()
            .get("x")
            .unwrap()
            .as_i64()
            .unwrap(),
        1
    );
}

// -- node truth state --------------------------------------------------------

pub async fn test_node_truth_state_round_trip(db: &dyn GraphDBTrait) {
    // Every backend that runs this suite stores truth state natively, so it
    // must say so: `build_truth_subspace` skips a backend that does not.
    assert!(db.supports_truth_state().await.unwrap());
    // Likewise for feedback weights: the improve `feedback_weights` stage
    // skips a backend that does not report them.
    assert!(db.supports_feedback_weights().await.unwrap());
    db.delete_graph().await.unwrap();

    let a = TestNode::new("ts_a", "A", "T", 0);
    let b = TestNode::new("ts_b", "B", "T", 0);
    db.add_nodes(&[&a, &b]).await.unwrap();

    let mut updates = HashMap::new();
    updates.insert(
        "ts_a".to_string(),
        NodeTruthState {
            truth_alignment: vec![0.1, 0.2, 0.3],
            truth_epoch: 5,
        },
    );
    // Epoch 0 is a legitimate real epoch and must survive as 0, not -1.
    updates.insert(
        "ts_b".to_string(),
        NodeTruthState {
            truth_alignment: vec![],
            truth_epoch: 0,
        },
    );

    let set_result = db.set_node_truth_state(&updates).await.unwrap();
    assert_eq!(set_result.get("ts_a"), Some(&true));
    assert_eq!(set_result.get("ts_b"), Some(&true));

    let got = db
        .get_node_truth_state(&["ts_a".to_string(), "ts_b".to_string()])
        .await
        .unwrap();

    let a_state = got.get("ts_a").expect("ts_a present");
    assert_eq!(a_state.truth_alignment, vec![0.1, 0.2, 0.3]);
    assert_eq!(a_state.truth_epoch, 5);

    let b_state = got.get("ts_b").expect("ts_b present");
    assert_eq!(b_state.truth_alignment, Vec::<f64>::new());
    assert_eq!(b_state.truth_epoch, 0);
}

pub async fn test_node_truth_state_missing_and_invalid(db: &dyn GraphDBTrait) {
    db.delete_graph().await.unwrap();

    // (a) never-added id -> absent from the result map.
    let ghost = db
        .get_node_truth_state(&["ghost".to_string()])
        .await
        .unwrap();
    assert!(!ghost.contains_key("ghost"));

    // (b) plain node with no truth props -> present with defaults ([], -1).
    let plain = TestNode::new("ts_plain", "P", "T", 0);
    db.add_node(&plain).await.unwrap();

    // (c) numeric-string epoch "3" parses to 3; non-array alignment -> [].
    db.add_node_raw(json!({
        "id": "ts_str",
        "name": "Str",
        "type": "T",
        "truth_epoch": "3",
        "truth_alignment": "not-an-array"
    }))
    .await
    .unwrap();

    // non-numeric epoch "bad" -> -1 sentinel.
    db.add_node_raw(json!({
        "id": "ts_bad",
        "name": "Bad",
        "type": "T",
        "truth_epoch": "bad"
    }))
    .await
    .unwrap();

    let got = db
        .get_node_truth_state(&[
            "ts_plain".to_string(),
            "ts_str".to_string(),
            "ts_bad".to_string(),
        ])
        .await
        .unwrap();

    let plain_state = got
        .get("ts_plain")
        .expect("ts_plain present with defaults, not omitted");
    assert_eq!(plain_state.truth_alignment, Vec::<f64>::new());
    assert_eq!(plain_state.truth_epoch, -1);

    let str_state = got.get("ts_str").expect("ts_str present");
    assert_eq!(str_state.truth_epoch, 3);
    assert_eq!(str_state.truth_alignment, Vec::<f64>::new());

    let bad_state = got.get("ts_bad").expect("ts_bad present");
    assert_eq!(bad_state.truth_epoch, -1);
}

/// `set_node_truth_state` must read-merge-write: writing `truth_alignment` /
/// `truth_epoch` onto a node must NOT clobber the node's other, pre-existing
/// properties. Seeds a node carrying a *custom* sibling property
/// (`feedback_weight`) that the fixed-schema `TestNode` doesn't have, so a
/// clobbering (delete-then-re-add-only-truth-fields) impl would be detected.
pub async fn test_node_truth_state_preserves_other_properties(db: &dyn GraphDBTrait) {
    db.delete_graph().await.unwrap();

    // Seed via add_node_raw so we can attach an arbitrary sibling property that
    // is not part of the truth-state payload.
    db.add_node_raw(json!({
        "id": "ts_pres",
        "name": "Preserved",
        "type": "Person",
        "value": 77,
        "feedback_weight": 0.42
    }))
    .await
    .unwrap();

    let mut updates = HashMap::new();
    updates.insert(
        "ts_pres".to_string(),
        NodeTruthState {
            truth_alignment: vec![0.7, 0.8],
            truth_epoch: 9,
        },
    );
    let set_result = db.set_node_truth_state(&updates).await.unwrap();
    assert_eq!(set_result.get("ts_pres"), Some(&true));

    // Fetch the *whole* node and assert the sibling props AND the freshly
    // written truth-state fields all coexist.
    let node = db
        .get_node("ts_pres")
        .await
        .unwrap()
        .expect("node should still exist");

    // Pre-existing siblings survived the truth-state write.
    assert_eq!(
        node.get("name").unwrap().as_str().unwrap(),
        "Preserved",
        "name must be preserved after set_node_truth_state"
    );
    assert_eq!(
        node.get("type").unwrap().as_str().unwrap(),
        "Person",
        "type must be preserved after set_node_truth_state"
    );
    assert_eq!(
        node.get("value").unwrap().as_i64().unwrap(),
        77,
        "value must be preserved after set_node_truth_state"
    );
    assert_eq!(
        node.get("feedback_weight").unwrap().as_f64().unwrap(),
        0.42,
        "custom sibling property feedback_weight must not be clobbered"
    );

    // The truth-state fields were actually written.
    let alignment: Vec<f64> = node
        .get("truth_alignment")
        .unwrap()
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_f64().unwrap())
        .collect();
    assert_eq!(alignment, vec![0.7, 0.8]);
    assert_eq!(node.get("truth_epoch").unwrap().as_i64().unwrap(), 9);

    // Cross-check the canonical reader agrees.
    let got = db
        .get_node_truth_state(&["ts_pres".to_string()])
        .await
        .unwrap();
    let state = got.get("ts_pres").expect("ts_pres present");
    assert_eq!(state.truth_alignment, vec![0.7, 0.8]);
    assert_eq!(state.truth_epoch, 9);
}

// -- node properties & feedback weights (issue #21) --------------------------

/// `update_node_property` must keep the node's edges and unrelated properties.
///
/// Note what this does and does not prove. The base-trait default implements
/// the method as `get_node` → `get_edges` → `delete_node` → `add_node_raw` →
/// `add_edges`, and on the happy path that sequence *does* restore the edges,
/// so this case passes against the default too — it pins the contract, not the
/// improvement. What the default cannot offer is atomicity: the five statements
/// share no transaction, so an interruption between the delete and the re-add
/// loses the node and its edges, and `get_edges` is `unwrap_or_default()`, so a
/// failed read drops every edge on the recreate. Reproducing either needs fault
/// injection this suite has no seam for; a backend that overrides the method
/// with an in-place write closes the window by construction.
pub async fn test_update_node_property_preserves_edges_and_siblings(db: &dyn GraphDBTrait) {
    db.delete_graph().await.unwrap();

    db.add_node_raw(json!({
        "id": "prop_a", "name": "A", "type": "Person", "value": 1, "keepme": "yes"
    }))
    .await
    .unwrap();
    db.add_node_raw(json!({
        "id": "prop_b", "name": "B", "type": "Person", "value": 2
    }))
    .await
    .unwrap();
    db.add_edge("prop_a", "prop_b", "knows", None)
        .await
        .unwrap();

    db.update_node_property("prop_a", "scratch", json!("written"))
        .await
        .unwrap();

    // The edge survived the property write.
    assert!(
        db.has_edge("prop_a", "prop_b", "knows").await.unwrap(),
        "update_node_property must not cascade the node's edges away"
    );

    let node = db
        .get_node("prop_a")
        .await
        .unwrap()
        .expect("node still exists");
    assert_eq!(node.get("scratch").unwrap().as_str().unwrap(), "written");
    assert_eq!(node.get("name").unwrap().as_str().unwrap(), "A");
    assert_eq!(node.get("type").unwrap().as_str().unwrap(), "Person");
    assert_eq!(
        node.get("keepme").unwrap().as_str().unwrap(),
        "yes",
        "unrelated properties must survive"
    );
}

/// The force path of a node write (`replace_nodes_raw` / `replace_nodes`,
/// Python `add_nodes(replace=True)`) stores the incoming node whole on every
/// backend, even where the plain `add_nodes_raw` keeps the stored one: the
/// Postgres adapter keeps an `Entity`'s first non-empty `description` across
/// runs (SDK-1694 F1, pinned in `pg_graph_integration.rs`), so a wrapper that
/// forgets to forward the force path fails this case there.
pub async fn test_replace_nodes_overwrites(db: &dyn GraphDBTrait) {
    db.delete_graph().await.unwrap();

    let entity = |description: &str, stamp: &str| {
        json!({
            "id": "rep_e", "name": "Alice", "type": "Entity",
            "description": description, "source_pipeline": stamp,
            "created_at": 1_700_000_000_000_i64, "updated_at": 1_700_000_000_000_i64,
        })
    };
    db.add_nodes_raw(vec![entity("first", "run-1")])
        .await
        .unwrap();

    db.replace_nodes_raw(vec![entity("edited", "run-2")])
        .await
        .unwrap();
    let node = db.get_node("rep_e").await.unwrap().expect("node exists");
    assert_eq!(node["description"], json!("edited"));
    assert_eq!(node["source_pipeline"], json!("run-2"));

    // The typed form takes the same path.
    db.replace_nodes(&[&entity("merged", "run-3")])
        .await
        .unwrap();
    let node = db.get_node("rep_e").await.unwrap().expect("node exists");
    assert_eq!(node["description"], json!("merged"));
    assert_eq!(node["source_pipeline"], json!("run-3"));

    // Through `update_node_property`, which changes one property on purpose.
    db.update_node_property("rep_e", "description", json!("set"))
        .await
        .unwrap();
    let node = db.get_node("rep_e").await.unwrap().expect("node exists");
    assert_eq!(node["description"], json!("set"));
    assert_eq!(node["name"], json!("Alice"));

    let metrics = db.get_graph_metrics(false).await.unwrap();
    assert_eq!(metrics.get("node_count").unwrap().as_i64().unwrap(), 1);
}

/// Round-trip for the batched node feedback-weight accessors.
///
/// Ids that do not exist, and ids that exist without a numeric
/// `feedback_weight`, are absent from the read — the documented contract.
pub async fn test_node_feedback_weight_round_trip(db: &dyn GraphDBTrait) {
    db.delete_graph().await.unwrap();

    db.add_node_raw(json!({"id": "fw_a", "name": "A", "type": "Person", "value": 1}))
        .await
        .unwrap();
    db.add_node_raw(json!({"id": "fw_b", "name": "B", "type": "Person", "value": 2}))
        .await
        .unwrap();
    // Exists, but never given a weight.
    db.add_node_raw(json!({"id": "fw_none", "name": "N", "type": "Person", "value": 3}))
        .await
        .unwrap();

    let mut updates = HashMap::new();
    updates.insert("fw_a".to_string(), 0.25);
    updates.insert("fw_b".to_string(), -1.5);
    // A node that is not in the graph at all.
    updates.insert("fw_ghost".to_string(), 9.0);

    let set_result = db.set_node_feedback_weights(&updates).await.unwrap();
    assert_eq!(set_result.get("fw_a"), Some(&true));
    assert_eq!(set_result.get("fw_b"), Some(&true));
    assert_eq!(
        set_result.get("fw_ghost"),
        Some(&false),
        "a missing node must report failure, not silent success"
    );

    let got = db
        .get_node_feedback_weights(&[
            "fw_a".to_string(),
            "fw_b".to_string(),
            "fw_none".to_string(),
            "fw_ghost".to_string(),
        ])
        .await
        .unwrap();

    assert_eq!(got.get("fw_a"), Some(&0.25));
    assert_eq!(got.get("fw_b"), Some(&-1.5));
    assert!(
        !got.contains_key("fw_none"),
        "a node with no weight is omitted"
    );
    assert!(!got.contains_key("fw_ghost"), "a missing node is omitted");

    assert!(
        db.get_node_feedback_weights(&[]).await.unwrap().is_empty(),
        "empty input yields an empty map"
    );
}

/// Writing a feedback weight must not clobber siblings or drop edges — the
/// same hazard as `test_update_node_property_preserves_edges_and_siblings`,
/// reached through the batched setter that the memify feedback path uses.
pub async fn test_node_feedback_weight_preserves_edges_and_siblings(db: &dyn GraphDBTrait) {
    db.delete_graph().await.unwrap();

    db.add_node_raw(json!({
        "id": "fwp_a", "name": "Keep", "type": "Person", "value": 5, "truth_epoch": 3
    }))
    .await
    .unwrap();
    db.add_node_raw(json!({"id": "fwp_b", "name": "Other", "type": "Person", "value": 6}))
        .await
        .unwrap();
    db.add_edge("fwp_a", "fwp_b", "knows", None).await.unwrap();

    let mut updates = HashMap::new();
    updates.insert("fwp_a".to_string(), 0.75);
    let set_result = db.set_node_feedback_weights(&updates).await.unwrap();
    assert_eq!(set_result.get("fwp_a"), Some(&true));

    assert!(
        db.has_edge("fwp_a", "fwp_b", "knows").await.unwrap(),
        "set_node_feedback_weights must not cascade edges away"
    );

    let node = db.get_node("fwp_a").await.unwrap().expect("still exists");
    assert_eq!(node.get("name").unwrap().as_str().unwrap(), "Keep");
    assert_eq!(node.get("value").unwrap().as_i64().unwrap(), 5);
    assert_eq!(
        node.get("truth_epoch").unwrap().as_i64().unwrap(),
        3,
        "a sibling property written by another subsystem must survive"
    );
    assert_eq!(node.get("feedback_weight").unwrap().as_f64().unwrap(), 0.75);
}

/// Round-trip for the batched edge feedback-weight accessors, addressed by
/// `edge_object_id` as Python's are, and the property-merge guarantee:
/// writing a weight keeps the edge's other properties.
pub async fn test_edge_feedback_weight_round_trip(db: &dyn GraphDBTrait) {
    db.delete_graph().await.unwrap();

    for id in ["efw_a", "efw_b"] {
        db.add_node_raw(json!({"id": id, "name": id, "type": "Person", "value": 0}))
            .await
            .unwrap();
    }

    // A cognify edge: Python's default properties, the id and 0.5 among them.
    let mut props: HashMap<Cow<'static, str>, serde_json::Value> = HashMap::new();
    props.insert(Cow::Borrowed("edge_text"), json!("keep this"));
    cognee_graph::ensure_default_edge_property_map(
        "efw_a",
        "efw_b",
        "knows",
        &mut props,
        "2026-12-03 10:00:00",
    );
    db.add_edge("efw_a", "efw_b", "knows", Some(props))
        .await
        .unwrap();

    let id = generate_edge_object_id("efw_a", "efw_b", "knows").to_string();
    let ghost = generate_edge_object_id("efw_a", "efw_b", "never_stored").to_string();

    let got = db
        .get_edge_feedback_weights(&[id.clone(), ghost.clone()])
        .await
        .unwrap();
    assert_eq!(
        got,
        HashMap::from([(id.clone(), 0.5)]),
        "the stamped default"
    );

    let updates = HashMap::from([(id.clone(), 0.75), (ghost.clone(), 0.9)]);
    let set_result = db.set_edge_feedback_weights(&updates).await.unwrap();
    assert_eq!(set_result.get(&id), Some(&true));
    assert_eq!(
        set_result.get(&ghost),
        Some(&false),
        "an edge that does not exist must report failure"
    );

    let got = db
        .get_edge_feedback_weights(&[id.clone(), ghost.clone()])
        .await
        .unwrap();
    assert_eq!(got.get(&id), Some(&0.75));
    assert!(!got.contains_key(&ghost));

    // The pre-existing edge properties survived the weight write.
    let edges = db.get_edges("efw_a").await.unwrap();
    let stored = edges
        .iter()
        .find(|e| e.0 == "efw_a" && e.1 == "efw_b" && e.2 == "knows")
        .expect("edge still present");
    assert_eq!(
        stored.3.get("edge_text").map(|v| v.as_str().unwrap()),
        Some("keep this"),
        "writing feedback_weight must merge, not replace, edge properties"
    );
    assert_eq!(stored.3.get("edge_object_id"), Some(&json!(id)));

    assert!(
        db.get_edge_feedback_weights(&[]).await.unwrap().is_empty(),
        "empty input yields an empty map"
    );
    assert!(
        db.set_edge_feedback_weights(&HashMap::new())
            .await
            .unwrap()
            .is_empty()
    );
}

/// Edges written before cognify stamped `edge_object_id` (SDK-1046 PR 1) are
/// found by the id their triple generates, and a missing weight reads as
/// Python's 0.5. The first weight write stores the id on the edge. An edge
/// that stores an id is found by that id only, as in Python.
pub async fn test_edge_feedback_weight_finds_unstamped_edges(db: &dyn GraphDBTrait) {
    db.delete_graph().await.unwrap();

    for id in ["old_a", "old_b"] {
        db.add_node_raw(json!({"id": id, "name": id, "type": "Person", "value": 0}))
            .await
            .unwrap();
    }
    let mut legacy: HashMap<Cow<'static, str>, serde_json::Value> = HashMap::new();
    legacy.insert(Cow::Borrowed("relationship_name"), json!("knows"));
    legacy.insert(Cow::Borrowed("ontology_valid"), json!("false"));
    db.add_edge("old_a", "old_b", "knows", Some(legacy))
        .await
        .unwrap();
    let mut custom: HashMap<Cow<'static, str>, serde_json::Value> = HashMap::new();
    custom.insert(Cow::Borrowed("edge_object_id"), json!("custom-edge-id"));
    custom.insert(Cow::Borrowed("feedback_weight"), json!(0.25));
    db.add_edge("old_a", "old_b", "likes", Some(custom))
        .await
        .unwrap();

    let legacy_id = generate_edge_object_id("old_a", "old_b", "knows").to_string();
    let custom_generated = generate_edge_object_id("old_a", "old_b", "likes").to_string();

    let found = db
        .find_edges_by_object_id(&[
            legacy_id.clone(),
            "custom-edge-id".to_string(),
            custom_generated.clone(),
        ])
        .await
        .unwrap();
    assert_eq!(found.len(), 2, "{found:?}");
    assert_eq!(
        found[&legacy_id],
        EdgeObjectMatch {
            key: ("old_a".into(), "old_b".into(), "knows".into()),
            feedback_weight: 0.5,
            stored_object_id: false,
        }
    );
    assert_eq!(found["custom-edge-id"].feedback_weight, 0.25);
    assert!(found["custom-edge-id"].stored_object_id);
    assert!(
        !found.contains_key(&custom_generated),
        "a stored id hides the generated one"
    );

    let written = db
        .set_edge_feedback_weights(&HashMap::from([(legacy_id.clone(), 0.55)]))
        .await
        .unwrap();
    assert_eq!(written, HashMap::from([(legacy_id.clone(), true)]));
    assert_eq!(
        db.get_edge_feedback_weights(std::slice::from_ref(&legacy_id))
            .await
            .unwrap(),
        HashMap::from([(legacy_id.clone(), 0.55)])
    );
    let edges = db.get_edges("old_a").await.unwrap();
    let stored = edges
        .iter()
        .find(|e| e.2 == "knows")
        .expect("edge still present");
    assert_eq!(
        stored.3.get("edge_object_id"),
        Some(&json!(legacy_id)),
        "the weight write stores the generated id"
    );
    assert_eq!(stored.3.get("ontology_valid"), Some(&json!("false")));
    let again = db
        .find_edges_by_object_id(std::slice::from_ref(&legacy_id))
        .await
        .unwrap();
    assert!(again[&legacy_id].stored_object_id);
}

/// Re-adding an existing node or edge keeps what `improve()` learned about
/// it (Python `test_learned_properties_survive_upsert.py`, commit
/// `07c010856`): the stored `feedback_weight` and, on nodes, the truth state
/// win over the defaults a re-add carries, through every write path, while
/// every other property is rewritten. A new element keeps what it was
/// written with.
pub async fn test_learned_properties_survive_upsert(db: &dyn GraphDBTrait) {
    db.delete_graph().await.unwrap();
    let node = |id: &str, description: &str| {
        json!({
            "id": id, "name": id, "type": "Thing",
            "description": description, "feedback_weight": 0.5,
        })
    };
    let weight = |id: &str| {
        let id = id.to_string();
        async move {
            db.get_node_feedback_weights(std::slice::from_ref(&id))
                .await
                .unwrap()[&id]
        }
    };
    let description = |id: &'static str| async move {
        db.get_node(id).await.unwrap().unwrap()["description"].clone()
    };

    db.add_nodes_raw(vec![node("lp_a", "a company"), node("lp_b", "b")])
        .await
        .unwrap();
    db.set_node_feedback_weights(&HashMap::from([("lp_a".to_string(), 0.9)]))
        .await
        .unwrap();
    let truth = NodeTruthState {
        truth_alignment: vec![1.0, 0.0],
        truth_epoch: 3,
    };
    db.set_node_truth_state(&HashMap::from([("lp_a".to_string(), truth.clone())]))
        .await
        .unwrap();

    db.add_nodes_raw(vec![node("lp_a", "a company that focuses on AI")])
        .await
        .unwrap();
    assert_eq!(weight("lp_a").await, 0.9, "the batch write kept the weight");
    assert_eq!(
        db.get_node_truth_state(&["lp_a".to_string()])
            .await
            .unwrap()["lp_a"],
        truth,
        "the batch write kept the truth state"
    );
    assert_eq!(
        description("lp_a").await,
        json!("a company that focuses on AI"),
        "every other property is rewritten"
    );

    db.add_node_raw(node("lp_a", "third")).await.unwrap();
    assert_eq!(
        weight("lp_a").await,
        0.9,
        "the single write kept the weight"
    );
    assert_eq!(description("lp_a").await, json!("third"));

    db.replace_nodes_raw(vec![node("lp_a", "fourth")])
        .await
        .unwrap();
    assert_eq!(weight("lp_a").await, 0.9, "the replacing write kept it");
    assert_eq!(description("lp_a").await, json!("fourth"));

    // Differing from the stored node only in the default weight.
    db.add_nodes_raw(vec![node("lp_a", "fourth")])
        .await
        .unwrap();
    assert_eq!(weight("lp_a").await, 0.9);
    assert_eq!(
        db.get_node_truth_state(&["lp_a".to_string()])
            .await
            .unwrap()["lp_a"],
        truth
    );

    db.add_nodes_raw(vec![node("lp_new", "fresh")])
        .await
        .unwrap();
    assert_eq!(weight("lp_new").await, 0.5, "a new node keeps its default");
    assert_eq!(weight("lp_b").await, 0.5, "an unrated node is untouched");

    let edge = |text: &str| {
        let mut props: HashMap<Cow<'static, str>, serde_json::Value> = HashMap::new();
        props.insert(Cow::Borrowed("edge_text"), json!(text));
        cognee_graph::ensure_default_edge_property_map(
            "lp_a",
            "lp_b",
            "helps",
            &mut props,
            "2026-12-04 10:00:00",
        );
        props
    };
    db.add_edges(&[(
        "lp_a".to_string(),
        "lp_b".to_string(),
        "helps".to_string(),
        edge("first"),
    )])
    .await
    .unwrap();
    let id = generate_edge_object_id("lp_a", "lp_b", "helps").to_string();
    db.set_edge_feedback_weights(&HashMap::from([(id.clone(), 0.8)]))
        .await
        .unwrap();
    let edge_state = || async {
        let edges = db.get_edges("lp_a").await.unwrap();
        let stored = edges
            .iter()
            .find(|e| e.0 == "lp_a" && e.1 == "lp_b" && e.2 == "helps")
            .expect("edge present")
            .3
            .clone();
        (
            stored["feedback_weight"].clone(),
            stored["edge_text"].clone(),
        )
    };

    db.add_edges(&[(
        "lp_a".to_string(),
        "lp_b".to_string(),
        "helps".to_string(),
        edge("second"),
    )])
    .await
    .unwrap();
    assert_eq!(edge_state().await, (json!(0.8), json!("second")));

    db.add_edge("lp_a", "lp_b", "helps", Some(edge("third")))
        .await
        .unwrap();
    assert_eq!(edge_state().await, (json!(0.8), json!("third")));
    assert_eq!(
        db.get_edge_feedback_weights(std::slice::from_ref(&id))
            .await
            .unwrap()[&id],
        0.8
    );

    db.add_edge("lp_b", "lp_a", "helps", Some(edge("fresh")))
        .await
        .unwrap();
    let edges = db.get_edges("lp_b").await.unwrap();
    let fresh = edges
        .iter()
        .find(|e| e.0 == "lp_b" && e.1 == "lp_a")
        .expect("new edge present");
    assert_eq!(
        fresh.3["feedback_weight"],
        json!(0.5),
        "a new edge keeps its default"
    );
}

/// [`GraphDBTrait::get_edge_feedback_weights_by_key`]: the weight of every
/// stored key (0.5 when an edge stores none), nothing for a missing key, and
/// a key matches its direction only.
pub async fn test_edge_feedback_weights_by_key(db: &dyn GraphDBTrait) {
    db.delete_graph().await.unwrap();
    for id in ["bk_a", "bk_b", "bk_c"] {
        db.add_node_raw(json!({"id": id, "name": id, "type": "Person", "value": 0}))
            .await
            .unwrap();
    }
    let mut weighted: HashMap<Cow<'static, str>, serde_json::Value> = HashMap::new();
    weighted.insert(Cow::Borrowed("feedback_weight"), json!(0.25));
    db.add_edge("bk_a", "bk_b", "knows", Some(weighted))
        .await
        .unwrap();
    db.add_edge("bk_b", "bk_c", "knows", Some(HashMap::new()))
        .await
        .unwrap();
    let key = |s: &str, t: &str, r: &str| (s.to_string(), t.to_string(), r.to_string());

    let got = db
        .get_edge_feedback_weights_by_key(&[
            key("bk_a", "bk_b", "knows"),
            key("bk_b", "bk_c", "knows"),
            key("bk_b", "bk_a", "knows"),
            key("bk_a", "bk_c", "knows"),
        ])
        .await
        .unwrap();
    assert_eq!(
        got,
        HashMap::from([
            (key("bk_a", "bk_b", "knows"), 0.25),
            (key("bk_b", "bk_c", "knows"), 0.5),
        ])
    );
    assert!(
        db.get_edge_feedback_weights_by_key(&[])
            .await
            .unwrap()
            .is_empty()
    );
}

/// A NUL byte inside a property *value* must not fail the write.
///
/// LLM- and PDF-derived text routinely carries a literal `0x00`, and Postgres
/// rejects one outright in a `jsonb` cast, so the property-update paths have to
/// strip it the way the bulk node/edge writes already do. The NUL is dropped,
/// not escaped, so the value reads back without it.
///
/// Only the value is in scope here. Ids and relationship names are deliberately
/// *not* sanitized on lookup paths — see the write-only-sanitization note in
/// `PgGraphAdapter::serialize_node_to_row`, which keeps Postgres, ladybug and
/// Python agreeing on whether a NUL-bearing key hits.
pub async fn test_property_writes_tolerate_nul_in_value(db: &dyn GraphDBTrait) {
    db.delete_graph().await.unwrap();

    for id in ["nul_a", "nul_b"] {
        db.add_node_raw(json!({"id": id, "name": id, "type": "Person", "value": 0}))
            .await
            .unwrap();
    }
    db.add_edge("nul_a", "nul_b", "knows", None).await.unwrap();

    db.update_node_property("nul_a", "note", json!("we\0ird"))
        .await
        .unwrap();

    let node = db.get_node("nul_a").await.unwrap().expect("still exists");
    assert_eq!(
        node.get("note").unwrap().as_str().unwrap(),
        "weird",
        "the NUL is stripped, leaving the rest of the value intact"
    );

    db.update_edge_property("nul_a", "nul_b", "knows", "note", json!("ed\0ge"))
        .await
        .unwrap();

    let edges = db.get_edges("nul_a").await.unwrap();
    let stored = edges
        .iter()
        .find(|e| e.0 == "nul_a" && e.1 == "nul_b" && e.2 == "knows")
        .expect("edge still present");
    assert_eq!(
        stored.3.get("note").and_then(|v| v.as_str()),
        Some("edge"),
        "edge property values are sanitized the same way"
    );
}

/// A non-finite weight must not come back as a readable weight, and must not
/// disturb the rest of the batch.
///
/// JSON has no infinity or NaN, and neither backend errors on one — Postgres
/// stores the *string* `"Infinity"` and ladybug serialises `null` — so the risk
/// is a junk property that silently reads back as absent while the write
/// reported success.
///
/// The per-key verdict is deliberately not asserted, because it legitimately
/// differs: the Postgres adapter drops such a key up front and reports `false`,
/// while ladybug writes JSON `null` and reports `true`. What both must agree on
/// is that the finite weight in the same batch lands and the non-finite one is
/// never readable.
pub async fn test_edge_feedback_weight_rejects_non_finite(db: &dyn GraphDBTrait) {
    db.delete_graph().await.unwrap();

    for id in ["nf_a", "nf_b"] {
        db.add_node_raw(json!({"id": id, "name": id, "type": "Person", "value": 0}))
            .await
            .unwrap();
    }
    db.add_edge("nf_a", "nf_b", "good", None).await.unwrap();
    db.add_edge("nf_a", "nf_b", "bad", None).await.unwrap();

    let good = ("nf_a".to_string(), "nf_b".to_string(), "good".to_string());
    let bad = ("nf_a".to_string(), "nf_b".to_string(), "bad".to_string());

    let mut updates = HashMap::new();
    updates.insert(good.clone(), 0.3);
    updates.insert(bad.clone(), f64::INFINITY);

    let result = db.set_edge_feedback_weights_by_key(&updates).await.unwrap();
    assert_eq!(
        result.get(&good),
        Some(&true),
        "the finite weight must still be written — one bad key must not fail the batch"
    );

    let good_id = generate_edge_object_id(&good.0, &good.1, &good.2).to_string();
    let bad_id = generate_edge_object_id(&bad.0, &bad.1, &bad.2).to_string();
    let got = db
        .get_edge_feedback_weights(&[good_id.clone(), bad_id.clone()])
        .await
        .unwrap();
    assert_eq!(got.get(&good_id), Some(&0.3));
    assert_eq!(
        got.get(&bad_id),
        Some(&0.5),
        "a non-finite weight must not read back as a usable weight: it reads as the default"
    );
}

// -- get_neighborhood --------------------------------------------------------

pub async fn test_get_neighborhood_depth1(db: &dyn GraphDBTrait) {
    db.delete_graph().await.unwrap();

    // Fixture: `seed` is the stored TARGET of `source -> seed` (rel "in") and
    // the stored SOURCE of `seed -> target` (rel "out"). `far` is two hops away
    // via `target -> far` and must NOT appear at depth 1.
    let seed = TestNode::new("seed", "Seed", "T", 0);
    let target = TestNode::new("target", "Target", "T", 0);
    let source = TestNode::new("source", "Source", "T", 0);
    let far = TestNode::new("far", "Far", "T", 0);
    db.add_nodes(&[&seed, &target, &source, &far])
        .await
        .unwrap();

    db.add_edge("seed", "target", "out", None).await.unwrap();
    db.add_edge("source", "seed", "in", None).await.unwrap();
    db.add_edge("target", "far", "out", None).await.unwrap();

    let (nodes, edges) = db.get_neighborhood(&["seed".to_string()], 1).await.unwrap();

    // Node set is exactly {seed, target, source} — not `far`.
    let node_ids: std::collections::HashSet<&str> =
        nodes.iter().map(|(id, _)| id.as_str()).collect();
    assert_eq!(node_ids.len(), 3, "expected exactly seed, target, source");
    assert!(node_ids.contains("seed"));
    assert!(node_ids.contains("target"));
    assert!(node_ids.contains("source"));
    assert!(!node_ids.contains("far"), "far is two hops away");

    // Exact-direction (anti-flip) assertions — the regression guard for
    // locked decision 6.
    let edge_set: std::collections::HashSet<(&str, &str, &str)> = edges
        .iter()
        .map(|(s, t, r, _)| (s.as_str(), t.as_str(), r.as_str()))
        .collect();
    assert!(
        edge_set.contains(&("source", "seed", "in")),
        "stored direction source->seed must be preserved, got {edge_set:?}"
    );
    assert!(
        edge_set.contains(&("seed", "target", "out")),
        "stored direction seed->target must be preserved, got {edge_set:?}"
    );
    // The flipped forms must be ABSENT.
    assert!(
        !edge_set.contains(&("seed", "source", "in")),
        "flipped edge seed->source must NOT appear"
    );
    assert!(
        !edge_set.contains(&("target", "seed", "out")),
        "flipped edge target->seed must NOT appear"
    );
    // The two-hop edge must not appear (far not in the resolved set).
    assert!(!edge_set.contains(&("target", "far", "out")));
    assert_eq!(edges.len(), 2, "exactly the two seed-incident edges");
}

pub async fn test_get_neighborhood_multiple_seeds(db: &dyn GraphDBTrait) {
    db.delete_graph().await.unwrap();

    // Two seeds (s1, s2) share one common neighbor (`shared`) and have one edge
    // directly between them.
    let s1 = TestNode::new("s1", "S1", "T", 0);
    let s2 = TestNode::new("s2", "S2", "T", 0);
    let shared = TestNode::new("shared", "Shared", "T", 0);
    db.add_nodes(&[&s1, &s2, &shared]).await.unwrap();

    db.add_edge("s1", "shared", "r", None).await.unwrap();
    db.add_edge("s2", "shared", "r", None).await.unwrap();
    db.add_edge("s1", "s2", "between", None).await.unwrap();

    let (nodes, edges) = db
        .get_neighborhood(&["s1".to_string(), "s2".to_string()], 1)
        .await
        .unwrap();

    // `shared` must appear exactly once (dedup across the two seeds).
    let shared_count = nodes.iter().filter(|(id, _)| id == "shared").count();
    assert_eq!(shared_count, 1, "shared neighbor must be deduped");
    assert_eq!(nodes.len(), 3, "expected exactly s1, s2, shared");

    // The seed-seed edge must appear exactly once.
    let between_count = edges
        .iter()
        .filter(|(s, t, r, _)| s == "s1" && t == "s2" && r == "between")
        .count();
    assert_eq!(between_count, 1, "seed-seed edge must appear exactly once");
    assert_eq!(edges.len(), 3, "all three edges, no duplicates");
}

/// The opt-in per-seed neighbour cap must mean the same thing on every
/// backend.
///
/// `COGNEE_TRIPLET_NEIGHBOR_CAP` turns the triplet retriever's seed expansion
/// into `get_neighborhood_scoped`, whose trait default narrows a full
/// neighbourhood client-side: per seed keep every neighbour that is itself a
/// seed, plus at most `cap` others — the smallest ids in byte order — then
/// return the subgraph induced on what is kept. `PgGraphAdapter` overrides it
/// with a `LATERAL`-per-seed cap in SQL so the hub fan-out never reaches the
/// induced-subgraph join, and "ORDER BY id COLLATE \"C\" LIMIT cap" has to
/// pick the same neighbours the Rust `BTreeSet` does. A divergence here is
/// invisible in latency and only shows up as different search results on one
/// backend.
///
/// The fixture is a hub: one seed with five non-seed neighbours whose ids sort
/// unambiguously, a second seed to pin that seed-to-seed edges survive the cap,
/// and an edge between two kept neighbours to pin that the result is the
/// induced subgraph rather than a star.
pub async fn test_get_neighborhood_scoped_cap_is_deterministic(db: &dyn GraphDBTrait) {
    use cognee_graph::NeighborhoodScope;

    db.delete_graph().await.unwrap();

    let ids = ["s1", "s2", "n1", "n2", "n3", "n4", "n5"];
    let nodes: Vec<TestNode> = ids.iter().map(|i| TestNode::new(i, i, "T", 0)).collect();
    db.add_nodes(&nodes.iter().collect::<Vec<_>>())
        .await
        .unwrap();

    db.add_edge("s1", "s2", "between", None).await.unwrap();
    for n in ["n1", "n2", "n3", "n4", "n5"] {
        db.add_edge("s1", n, "r", None).await.unwrap();
    }
    // An edge between two of the kept neighbours: present in the induced
    // subgraph, and the pair that proves the result is not just the star.
    db.add_edge("n1", "n2", "side", None).await.unwrap();

    let seeds = vec!["s1".to_string(), "s2".to_string()];
    let uncapped = db.get_neighborhood(&seeds, 1).await.unwrap();

    for cap in [1usize, 2, 3, 5, 9] {
        let scope = NeighborhoodScope {
            max_neighbors_per_seed: Some(cap),
            ..Default::default()
        };
        let (nodes, edges) = db.get_neighborhood_scoped(&seeds, 1, &scope).await.unwrap();

        // The reference semantics, computed over the uncapped result.
        let (want_nodes, want_edges) = cognee_graph::apply_neighborhood_scope(
            &seeds,
            1,
            uncapped.0.clone(),
            uncapped.1.clone(),
            &scope,
        );

        let got: std::collections::BTreeSet<&str> =
            nodes.iter().map(|(id, _)| id.as_str()).collect();
        let want: std::collections::BTreeSet<&str> =
            want_nodes.iter().map(|(id, _)| id.as_str()).collect();
        assert_eq!(
            got, want,
            "cap {cap}: the backend kept a different neighbour set than              apply_neighborhood_scope, so the same cap means two things"
        );
        assert!(
            got.contains("s1") && got.contains("s2"),
            "cap {cap}: a seed is never capped away"
        );

        let got_e: std::collections::BTreeSet<(&str, &str, &str)> = edges
            .iter()
            .map(|(s, t, r, _)| (s.as_str(), t.as_str(), r.as_str()))
            .collect();
        let want_e: std::collections::BTreeSet<(&str, &str, &str)> = want_edges
            .iter()
            .map(|(s, t, r, _)| (s.as_str(), t.as_str(), r.as_str()))
            .collect();
        assert_eq!(got_e, want_e, "cap {cap}: induced edge sets differ");
        assert!(
            got_e.contains(&("s1", "s2", "between")),
            "cap {cap}: the seed-to-seed edge must always survive"
        );
    }

    // A cap at or above the real fan-out, and the default scope, are both the
    // identity — the default is what every uncapped deployment runs.
    let noop = db
        .get_neighborhood_scoped(&seeds, 1, &NeighborhoodScope::default())
        .await
        .unwrap();
    assert_eq!(noop.0.len(), uncapped.0.len());
    assert_eq!(noop.1.len(), uncapped.1.len());
}

pub async fn test_get_neighborhood_empty_seeds(db: &dyn GraphDBTrait) {
    db.delete_graph().await.unwrap();

    // Empty seeds must short-circuit to an empty result without issuing a query
    // that would error on an empty `IN (...)` / `unnest`.
    let (nodes, edges) = db.get_neighborhood(&[], 1).await.unwrap();
    assert!(nodes.is_empty());
    assert!(edges.is_empty());
}

// -- NUL bytes ---------------------------------------------------------------

/// A NUL byte in node or edge text must never break persistence.
///
/// PDF-extracted chunk text routinely contains a literal `0x00`. Postgres
/// cannot store it in `varchar` and its `jsonb` parser rejects the escape
/// `serde_json` emits for it, so before `cognee_utils::sanitize` the very first
/// `add_nodes` of a cognify run died — after both LLM stages had been paid for.
///
/// Backends differ in what they *store*: the Postgres adapters strip the NUL,
/// Ladybug keeps it. Both are acceptable, so this asserts the contract they do
/// share — the write succeeds, the row is retrievable, and every non-NUL
/// character survives in order.
pub async fn test_nul_bytes_in_text_are_persistable(db: &dyn GraphDBTrait) {
    db.delete_graph().await.unwrap();

    let dirty_name = "Nikola\0 Tesla";
    let dirty_body = "page 1\0page 2";
    let node = json!({
        "id": "nul1",
        "name": dirty_name,
        "type": "Person",
        "text": dirty_body,
        "nested": {"inner": ["a\0b"]},
    });
    db.add_node_raw(node).await.unwrap();

    let other = json!({"id": "nul2", "name": "Clean", "type": "Person"});
    db.add_node_raw(other).await.unwrap();

    let edge: EdgeData = (
        "nul1".to_string(),
        "nul2".to_string(),
        "knows".to_string(),
        HashMap::from([(Cow::Borrowed("edge_text"), json!("described\0relationship"))]),
    );
    db.add_edges(&[edge]).await.unwrap();

    let fetched = db
        .get_node("nul1")
        .await
        .unwrap()
        .expect("the node must be retrievable after a write carrying NUL bytes");

    let strip = |s: &str| s.replace('\0', "");
    assert_eq!(
        strip(fetched.get("name").unwrap().as_str().unwrap()),
        strip(dirty_name),
        "every non-NUL character of `name` must survive"
    );
    assert_eq!(
        strip(fetched.get("text").unwrap().as_str().unwrap()),
        strip(dirty_body),
        "every non-NUL character of a JSON property must survive"
    );

    assert!(
        db.has_edge("nul1", "nul2", "knows").await.unwrap(),
        "an edge whose properties carry NUL bytes must still be written"
    );

    // Two edges whose relationship names differ *only* by an embedded NUL
    // collapse to one row once sanitized. They must be deduplicated before the
    // insert is built: on Postgres both would otherwise reach a single
    // `INSERT ... ON CONFLICT DO UPDATE`, which fails with `21000: ON CONFLICT
    // DO UPDATE command cannot affect row a second time` and aborts the batch.
    let colliding: Vec<EdgeData> = vec![
        (
            "nul1".to_string(),
            "nul2".to_string(),
            "cite\0s".to_string(),
            HashMap::from([(Cow::Borrowed("edge_text"), json!("first"))]),
        ),
        (
            "nul1".to_string(),
            "nul2".to_string(),
            "cites".to_string(),
            HashMap::from([(Cow::Borrowed("edge_text"), json!("second"))]),
        ),
    ];
    db.add_edges(&colliding)
        .await
        .expect("edges colliding only after NUL removal must not abort the batch");

    // Reads must use the same key as writes. Probing with the *same* NUL-bearing
    // relationship name that was just written has to find the edge, whichever
    // way the backend chose to store it: Ladybug keeps the NUL and matches the
    // raw name, the Postgres adapters strip it on both sides and match the
    // sanitized one. Before this was asserted, `has_edge`/`has_edges` on
    // Postgres bound the raw string, so the lookup either missed (dedup
    // misfires, callers re-add) or the driver rejected the statement outright
    // with `invalid byte sequence for encoding "UTF8": 0x00`.
    assert!(
        db.has_edge("nul1", "nul2", "cite\0s")
            .await
            .expect("probing with a NUL-bearing relationship name must not error"),
        "an edge written under a NUL-bearing relationship name must be found by that same name"
    );

    let probe: Vec<EdgeData> = vec![(
        "nul1".to_string(),
        "nul2".to_string(),
        "cite\0s".to_string(),
        HashMap::new(),
    )];
    let present = db
        .has_edges(&probe)
        .await
        .expect("batch-probing with a NUL-bearing relationship name must not error");
    assert_eq!(
        present.len(),
        1,
        "has_edges must report the NUL-bearing edge as present, got {present:?}"
    );

    // The clean spelling of the same name is the *other* half of the contract:
    // on Postgres it is the stored key, on Ladybug it is the second colliding
    // edge written above. Either way it must be present.
    assert!(
        db.has_edge("nul1", "nul2", "cites")
            .await
            .expect("probing with the sanitized relationship name must not error"),
        "the sanitized spelling of the relationship must also resolve"
    );
}

// -- temporal reads (SDK-1061) -----------------------------------------------

/// Ids of the Timestamp nodes [`seed_temporal_fixture`] writes.
struct TemporalFixture {
    day: String,
    year: String,
    legacy: String,
    later: String,
}

/// The Timestamp-node graph default cognify writes: chunks `contains` the
/// timestamps they name and the entities they mention, entities reach
/// timestamps through `*_at` edges. Plus the shapes that must NOT anchor.
async fn seed_temporal_fixture(db: &dyn GraphDBTrait) -> TemporalFixture {
    use cognee_models::Timestamp;

    db.delete_graph().await.unwrap();
    let day = Timestamp::from_text("1965-03-18").unwrap();
    let year = Timestamp::from_text("1965").unwrap();
    let later = Timestamp::from_text("1970-07-01").unwrap();
    db.add_nodes(&[&day, &year, &later]).await.unwrap();

    // A Timestamp written before `time_until` existed (the temporal-event
    // pipeline's): it spans one second from noon on the day.
    let legacy_at = day.time_at + 12 * 3_600_000;
    db.add_node_raw(json!({
        "id": "ts_legacy", "name": "noon", "type": "Timestamp", "time_at": legacy_at,
    }))
    .await
    .unwrap();
    // Not usable as a time: no integer `time_at`, so never in any window.
    db.add_node_raw(json!({
        "id": "ts_broken", "name": "broken", "type": "Timestamp", "time_at": "soon",
    }))
    .await
    .unwrap();
    // Carries a period but is no Timestamp, so the type filter must drop it.
    db.add_node_raw(json!({
        "id": "not_a_ts", "name": "imposter", "type": "Entity", "time_at": day.time_at,
        "time_until": day.time_until,
    }))
    .await
    .unwrap();
    for (id, node_type) in [
        ("c_day", "DocumentChunk"),
        ("c_year", "DocumentChunk"),
        ("c_via", "DocumentChunk"),
        ("c_none", "DocumentChunk"),
        ("c_mentions", "DocumentChunk"),
        ("c_legacy", "DocumentChunk"),
        ("c_imposter", "DocumentChunk"),
        ("c_broken", "DocumentChunk"),
        ("e_launch", "Entity"),
        ("e_hub", "Entity"),
        ("e_later", "Entity"),
        ("e_typed", "EntityType"),
    ] {
        db.add_node_raw(json!({"id": id, "name": id, "type": node_type}))
            .await
            .unwrap();
    }
    let (day_id, year_id, later_id) = (
        day.base.id.to_string(),
        year.base.id.to_string(),
        later.base.id.to_string(),
    );
    for (source, target, relationship) in [
        ("c_day", day_id.as_str(), "contains"),
        ("c_year", year_id.as_str(), "contains"),
        ("c_via", "e_launch", "contains"),
        ("e_launch", day_id.as_str(), "happened_at"),
        ("c_via", "e_later", "contains"),
        ("e_later", later_id.as_str(), "born_at"),
        ("e_hub", year_id.as_str(), "started_at"),
        ("c_none", "e_later", "contains"),
        // Not a `contains` edge: the entity's date does not reach the chunk.
        ("c_mentions", "e_launch", "mentions"),
        ("c_legacy", "ts_legacy", "contains"),
        ("c_imposter", "not_a_ts", "contains"),
        ("c_broken", "ts_broken", "contains"),
        // Through a node that is no Entity: not an anchor either.
        ("c_none", "e_typed", "contains"),
        ("e_typed", day_id.as_str(), "defined_at"),
    ] {
        db.add_edge(source, target, relationship, None)
            .await
            .unwrap();
    }
    TemporalFixture {
        day: day_id,
        year: year_id,
        legacy: "ts_legacy".to_string(),
        later: later_id,
    }
}

fn id_set(values: &[&str]) -> std::collections::HashSet<String> {
    values.iter().map(|value| (*value).to_string()).collect()
}

/// The window shapes the native implementations are compared to the default
/// on: open, closed, open-ended either way, and one that matches nothing.
fn temporal_windows(day: &cognee_models::Timestamp) -> [(Option<i64>, Option<i64>); 5] {
    [
        (None, None),
        (Some(day.time_at), Some(day.time_until)),
        (Some(day.time_until), None),
        (None, Some(day.time_at)),
        (Some(0), Some(1)),
    ]
}

/// `get_timestamps_in_range` finds the Timestamp nodes overlapping a window,
/// ordered by `(time_at, id)`, and the backend's implementation agrees with
/// the trait default (`cognee_graph::default_timestamps_in_range`) on every
/// window shape.
pub async fn test_get_timestamps_in_range_matches_default(db: &dyn GraphDBTrait) {
    let fx = seed_temporal_fixture(db).await;
    let day = cognee_models::Timestamp::from_text("1965-03-18").unwrap();

    let in_day = db
        .get_timestamps_in_range(Some(day.time_at), Some(day.time_until))
        .await
        .unwrap();
    let got: Vec<&str> = in_day.iter().map(|ts| ts.id.as_str()).collect();
    // The year starts first, then the day, then the legacy second at noon.
    assert_eq!(got, [fx.year.as_str(), fx.day.as_str(), fx.legacy.as_str()]);
    let day_row = &in_day[1];
    assert_eq!(day_row.timestamp_str.as_deref(), Some("1965-03-18"));
    assert_eq!(
        (day_row.time_at, day_row.time_until),
        (day.time_at, day.time_until)
    );
    assert_eq!(in_day[2].time_until, in_day[2].time_at + 1000);

    // An end equal to a period's start excludes it (half-open window).
    let before_day = db
        .get_timestamps_in_range(None, Some(day.time_at))
        .await
        .unwrap();
    assert_eq!(
        before_day
            .iter()
            .map(|ts| ts.id.as_str())
            .collect::<Vec<_>>(),
        [fx.year.as_str()]
    );

    for (start, end) in temporal_windows(&day) {
        let native = db.get_timestamps_in_range(start, end).await.unwrap();
        let default = cognee_graph::default_timestamps_in_range(db, start, end)
            .await
            .unwrap();
        assert_eq!(native, default, "window {start:?}..{end:?}");
    }
    let everything = db.get_timestamps_in_range(None, None).await.unwrap();
    assert_eq!(
        everything.len(),
        4,
        "all four parseable Timestamps: {everything:?}"
    );
    assert!(everything.iter().any(|ts| ts.id == fx.later));
}

/// `get_temporal_anchors` finds which candidates reach the window — directly,
/// or (for a chunk) through an `Entity` it `contains` — and the backend's
/// implementation agrees with the trait default
/// (`cognee_graph::default_temporal_anchors`) on every window shape.
pub async fn test_get_temporal_anchors_matches_default(db: &dyn GraphDBTrait) {
    let fx = seed_temporal_fixture(db).await;
    let day = cognee_models::Timestamp::from_text("1965-03-18").unwrap();
    let chunks: Vec<String> = [
        "c_day",
        "c_year",
        "c_via",
        "c_none",
        "c_mentions",
        "c_legacy",
        "c_imposter",
        "c_broken",
        "c_missing",
    ]
    .iter()
    .map(|id| (*id).to_string())
    .collect();
    let entities: Vec<String> = ["e_hub", "e_later", "e_missing"]
        .iter()
        .map(|id| (*id).to_string())
        .collect();

    let anchors = db
        .get_temporal_anchors(&chunks, &entities, Some(day.time_at), Some(day.time_until))
        .await
        .unwrap();
    assert_eq!(
        anchors.timestamp_ids,
        id_set(&[&fx.day, &fx.year, &fx.legacy])
    );
    assert_eq!(
        anchors.chunk_ids,
        id_set(&["c_day", "c_year", "c_via", "c_legacy"])
    );
    // e_hub directly; e_launch through c_via (it is not a candidate itself).
    assert_eq!(anchors.entity_ids, id_set(&["e_hub", "e_launch"]));
    assert_eq!(anchors.chunk_timestamps["c_day"], id_set(&[&fx.day]));
    assert_eq!(anchors.chunk_timestamps["c_year"], id_set(&[&fx.year]));
    assert_eq!(anchors.chunk_timestamps["c_via"], id_set(&[&fx.day]));
    assert_eq!(anchors.chunk_timestamps.len(), 4);

    for (start, end) in temporal_windows(&day) {
        let native = db
            .get_temporal_anchors(&chunks, &entities, start, end)
            .await
            .unwrap();
        let default = cognee_graph::default_temporal_anchors(db, &chunks, &entities, start, end)
            .await
            .unwrap();
        assert_eq!(native, default, "window {start:?}..{end:?}");
    }
    // The open window also reaches the later timestamp, through e_later.
    let open = db
        .get_temporal_anchors(&chunks, &entities, None, None)
        .await
        .unwrap();
    assert!(open.timestamp_ids.contains(&fx.later));
    assert!(open.chunk_ids.contains("c_none"));

    // No candidates: nothing is anchored.
    let none = db.get_temporal_anchors(&[], &[], None, None).await.unwrap();
    assert!(none.is_empty());
    assert_eq!(none, cognee_graph::TemporalAnchors::default());
}

// -- bounded graph-view reads (SDK-610 / SDK-786 / SDK-794) -------------------

/// A node with a large-ish `text` property and a small `value`, so a
/// projected read is observable.
fn view_node(id: &str, node_type: &str) -> serde_json::Value {
    json!({
        "id": id,
        "name": format!("name-{id}"),
        "type": node_type,
        "text": format!("long text of {id}"),
        "value": 7,
    })
}

/// Two seeds: `s1` is a hub with five neighbours (`a1..a5`, plus an edge
/// between `a1` and `a2` and a self-loop on `a3`), `s2` has `b1` (incoming)
/// and `b2`. Second hop: `a1 -> c1`, `b1 -> c2`; third hop `c2 -> c3`.
async fn seed_view_fixture(db: &dyn GraphDBTrait) {
    db.delete_graph().await.unwrap();
    let ids = [
        "s1", "s2", "a1", "a2", "a3", "a4", "a5", "b1", "b2", "c1", "c2", "c3", "lonely",
    ];
    db.add_nodes_raw(ids.iter().map(|id| view_node(id, "T")).collect())
        .await
        .unwrap();
    let edges = [
        ("s1", "s2", "between"),
        ("s1", "a1", "r"),
        ("s1", "a2", "r"),
        ("s1", "a3", "r"),
        ("s1", "a4", "r"),
        ("s1", "a5", "r"),
        ("a1", "a2", "side"),
        ("a3", "a3", "loop"),
        ("b1", "s2", "r"),
        ("s2", "b2", "r"),
        ("a1", "c1", "r"),
        ("b1", "c2", "r"),
        ("c2", "c3", "r"),
    ];
    let edges: Vec<EdgeData> = edges
        .iter()
        .map(|(s, t, r)| {
            let mut props = HashMap::new();
            props.insert(Cow::Borrowed("weight"), json!(1));
            (s.to_string(), t.to_string(), r.to_string(), props)
        })
        .collect();
    db.add_edges(&edges).await.unwrap();
}

fn strings(values: &[&str]) -> Vec<String> {
    values.iter().map(|s| s.to_string()).collect()
}

fn members_of(hood: &cognee_graph::BoundedNeighborhood) -> Vec<(String, usize)> {
    hood.nodes.iter().map(|n| (n.id.clone(), n.hops)).collect()
}

fn edge_keys_of(hood: &cognee_graph::BoundedNeighborhood) -> Vec<(String, String, String)> {
    hood.edges
        .iter()
        .map(|(s, t, r, _)| (s.clone(), t.clone(), r.clone()))
        .collect()
}

/// `get_top_degree_node_ids` ranks by degree then id, fills with edgeless
/// nodes in id order, and agrees with the trait default.
pub async fn test_get_top_degree_node_ids_matches_default(db: &dyn GraphDBTrait) {
    seed_view_fixture(db).await;

    // Degrees: s1 6; a1, a3 (the loop counts twice) and s2 3; a2, b1 and
    // c2 2; the rest 1; lonely 0.
    let top = db.get_top_degree_node_ids(4).await.unwrap();
    assert_eq!(top, strings(&["s1", "a1", "a3", "s2"]));
    for k in [1usize, 3, 4, 12, 13, 50] {
        let native = db.get_top_degree_node_ids(k).await.unwrap();
        let default = cognee_graph::default_top_degree_node_ids(db, k)
            .await
            .unwrap();
        assert_eq!(native, default, "top_k {k}");
        assert_eq!(native.len(), k.min(13), "top_k {k}");
    }
    let all = db.get_top_degree_node_ids(50).await.unwrap();
    assert_eq!(all.last().map(String::as_str), Some("lonely"));

    // An edgeless graph still yields seeds, in id order.
    db.delete_graph().await.unwrap();
    db.add_nodes_raw(vec![
        view_node("z", "T"),
        view_node("m", "T"),
        view_node("b", "T"),
    ])
    .await
    .unwrap();
    assert_eq!(
        db.get_top_degree_node_ids(2).await.unwrap(),
        strings(&["b", "m"])
    );

    assert!(matches!(
        db.get_top_degree_node_ids(0).await,
        Err(cognee_graph::GraphDBError::InvalidArgument(_))
    ));
}

/// `get_bounded_neighborhood` follows the shared membership rule — seeds
/// first, then the budget shared round robin over the frontier — and returns
/// exactly what the trait default returns, nodes, hops, edges and kept
/// properties alike.
pub async fn test_get_bounded_neighborhood_matches_default(db: &dyn GraphDBTrait) {
    seed_view_fixture(db).await;

    // A missing seed takes no slot, a repeated one counts once.
    let seeds = strings(&["s1", "s2", "ghost", "s1"]);
    let hood = db
        .get_bounded_neighborhood(&seeds, 2, 6, None)
        .await
        .unwrap();
    assert_eq!(
        members_of(&hood),
        vec![
            ("s1".to_string(), 0),
            ("s2".to_string(), 0),
            ("a1".to_string(), 1),
            ("b1".to_string(), 1),
            ("a2".to_string(), 1),
            ("b2".to_string(), 1),
        ],
        "round robin: s1's first, s2's first, s1's second, s2's second"
    );
    let e = |s: &str, t: &str, r: &str| (s.to_string(), t.to_string(), r.to_string());
    assert_eq!(
        edge_keys_of(&hood),
        vec![
            e("s1", "s2", "between"),
            e("s1", "a1", "r"),
            e("b1", "s2", "r"),
            e("a1", "a2", "side"),
            e("s1", "a2", "r"),
            e("s2", "b2", "r"),
        ],
        "induced edges, stored direction, ordered by their later endpoint"
    );
    assert!(
        hood.nodes.iter().all(|n| n.data.contains_key("text")),
        "no projection keeps every property"
    );

    // A budget that covers everything equals the unbounded neighbourhood.
    let wide = db
        .get_bounded_neighborhood(&strings(&["s1", "s2"]), 2, 100, None)
        .await
        .unwrap();
    let (full_nodes, full_edges) = db
        .get_neighborhood(&strings(&["s1", "s2"]), 2)
        .await
        .unwrap();
    let got: std::collections::BTreeSet<&str> = wide.nodes.iter().map(|n| n.id.as_str()).collect();
    let want: std::collections::BTreeSet<&str> =
        full_nodes.iter().map(|(id, _)| id.as_str()).collect();
    assert_eq!(got, want);
    assert!(!got.contains("c3"), "c3 is three hops away");
    assert_eq!(wide.edges.len(), full_edges.len(), "each edge once");
    let hops = wide.hop_distances();
    assert_eq!(hops.get("c1"), Some(&2));
    assert_eq!(hops.get("a3"), Some(&1));

    // Every bound, with and without projection, matches the default.
    let keys = vec!["value".to_string()];
    for (seed_ids, depth, max_nodes) in [
        (strings(&["s1"]), 1usize, 3usize),
        (strings(&["s1"]), 3, 100),
        (strings(&["s2", "s1"]), 2, 9),
        (strings(&["c3"]), 3, 5),
        (strings(&["lonely", "s2"]), 2, 4),
        (strings(&["s1", "s2"]), 1, 1),
    ] {
        for projection in [None, Some(keys.as_slice())] {
            let native = db
                .get_bounded_neighborhood(&seed_ids, depth, max_nodes, projection)
                .await
                .unwrap();
            let default = cognee_graph::default_bounded_neighborhood(
                db, &seed_ids, depth, max_nodes, projection,
            )
            .await
            .unwrap();
            let label = format!("{seed_ids:?} depth {depth} max {max_nodes} keys {projection:?}");
            assert_eq!(members_of(&native), members_of(&default), "{label}");
            assert_eq!(edge_keys_of(&native), edge_keys_of(&default), "{label}");
            assert!(native.len() <= max_nodes, "{label}");
            for (n, d) in native.nodes.iter().zip(&default.nodes) {
                assert_eq!(n.data, d.data, "{label}: properties of {}", n.id);
            }
            if projection.is_some() {
                for node in &native.nodes {
                    let mut kept: Vec<&str> = node.data.keys().map(|k| k.as_ref()).collect();
                    kept.sort_unstable();
                    assert_eq!(kept, ["id", "name", "type", "value"], "{label}");
                }
            }
            // The chunk contract: every edge arrives with or after both
            // endpoints, and every edge arrives once.
            let edge_count = native.edges.len();
            let mut delivered: std::collections::HashSet<String> = Default::default();
            let mut delivered_edges = 0;
            for (nodes, edges) in native.into_chunks(2) {
                delivered.extend(nodes.into_iter().map(|(id, _)| id));
                for (s, t, _, _) in edges {
                    assert!(delivered.contains(&s) && delivered.contains(&t), "{label}");
                    delivered_edges += 1;
                }
            }
            assert_eq!(delivered_edges, edge_count, "{label}");
        }
    }

    // Nothing to seed from is an empty read; bad bounds fail before any read.
    let empty = db.get_bounded_neighborhood(&[], 2, 10, None).await.unwrap();
    assert!(empty.is_empty());
    let ghosts = db
        .get_bounded_neighborhood(&strings(&["ghost"]), 2, 10, None)
        .await
        .unwrap();
    assert!(ghosts.is_empty() && ghosts.edges.is_empty());
    for (depth, max_nodes) in [(0usize, 10usize), (1, 0)] {
        assert!(matches!(
            db.get_bounded_neighborhood(&strings(&["s1"]), depth, max_nodes, None)
                .await,
            Err(cognee_graph::GraphDBError::InvalidArgument(_))
        ));
    }
}

/// `get_entity_type_names` follows outgoing `is_a` edges to `EntityType`
/// nodes only, and agrees with the trait default.
pub async fn test_get_entity_type_names_matches_default(db: &dyn GraphDBTrait) {
    db.delete_graph().await.unwrap();
    db.add_nodes_raw(vec![
        view_node("alice", "Entity"),
        view_node("bob", "Entity"),
        view_node("carol", "Entity"),
        view_node("dave", "Entity"),
        view_node("erin", "Entity"),
        json!({"id": "t-person", "name": "Person", "type": "EntityType"}),
        json!({"id": "t-human", "name": "Human", "type": "EntityType"}),
        json!({"id": "t-unnamed", "name": "", "type": "EntityType"}),
        json!({"id": "not-a-type", "name": "Chunk", "type": "DocumentChunk"}),
    ])
    .await
    .unwrap();
    let edges: Vec<EdgeData> = [
        ("alice", "t-person", "is_a"),
        // Two types: the smaller name wins on every backend.
        ("bob", "t-person", "is_a"),
        ("bob", "t-human", "is_a"),
        // An `is_a` into a non-type node does not count.
        ("carol", "not-a-type", "is_a"),
        // Another relation into a type does not count.
        ("dave", "t-person", "mentions"),
        // An unnamed type labels nothing.
        ("erin", "t-unnamed", "is_a"),
        // Incoming `is_a` (type -> entity) does not name the entity's type.
        ("t-human", "carol", "is_a"),
    ]
    .iter()
    .map(|(s, t, r)| (s.to_string(), t.to_string(), r.to_string(), HashMap::new()))
    .collect();
    db.add_edges(&edges).await.unwrap();

    let ids = strings(&["alice", "bob", "carol", "dave", "erin", "ghost", "alice"]);
    let names = db.get_entity_type_names(&ids).await.unwrap();
    let mut got: Vec<(&str, &str)> = names
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    got.sort_unstable();
    assert_eq!(got, [("alice", "Person"), ("bob", "Human")]);

    let default = cognee_graph::default_entity_type_names(db, &ids)
        .await
        .unwrap();
    assert_eq!(names, default);
    assert!(db.get_entity_type_names(&[]).await.unwrap().is_empty());
}

/// An entity several documents typed differently keeps one `is_a` edge per
/// type (SDK-1694): the edges are keyed on (source, target, label), so two
/// `is_a` edges from one entity are two edges, and writing them again — the
/// next cognify run — neither duplicates nor drops either.
pub async fn test_entity_with_several_is_a_edges(db: &dyn GraphDBTrait) {
    db.delete_graph().await.unwrap();
    db.add_nodes_raw(vec![
        view_node("apple", "Entity"),
        json!({"id": "t-company", "name": "company", "type": "EntityType"}),
        json!({"id": "t-fruit", "name": "fruit", "type": "EntityType"}),
    ])
    .await
    .unwrap();
    let is_a = |target: &str| -> EdgeData {
        (
            "apple".to_string(),
            target.to_string(),
            "is_a".to_string(),
            HashMap::new(),
        )
    };
    let edges = vec![is_a("t-company"), is_a("t-fruit")];
    db.add_edges(&edges).await.unwrap();
    db.add_edges(&edges).await.unwrap();

    let mut targets: Vec<String> = db
        .get_edges("apple")
        .await
        .unwrap()
        .into_iter()
        .filter(|(source, _, label, _)| source == "apple" && label == "is_a")
        .map(|(_, target, _, _)| target)
        .collect();
    targets.sort_unstable();
    assert_eq!(targets, ["t-company", "t-fruit"]);

    let mut found: Vec<String> = db
        .has_edges(&edges)
        .await
        .unwrap()
        .into_iter()
        .map(|(_, target, _, _)| target)
        .collect();
    found.sort_unstable();
    assert_eq!(found, ["t-company", "t-fruit"]);

    // The one-name lookup picks one of them, the same way on every backend.
    let names = db
        .get_entity_type_names(&strings(&["apple"]))
        .await
        .unwrap();
    assert_eq!(names.get("apple").map(String::as_str), Some("company"));
}

/// `find_edge_type_points_in_use` (SDK-709) answers on `EdgeType` point ids,
/// so texts that normalise to one point keep each other in use (SDK-2001):
/// case, spaces vs `_`, apostrophes, and the edge_text vs relationship-name
/// fallback all follow `EdgeType::point_id_for`. Checked against the expected
/// set and against the full-scan default, with a small ask (which pgGraph
/// narrows in SQL) and with an ask of more texts than edges remain (which it
/// reads unnarrowed). Non-ASCII texts cover the part of the narrowing that
/// Postgres's own case folding must not decide.
pub async fn test_find_edge_type_points_in_use_matches_default(db: &dyn GraphDBTrait) {
    use cognee_models::EdgeType;
    use std::collections::HashSet;

    db.delete_graph().await.unwrap();
    let ids = ["pa", "pb", "pc", "pd"];
    db.add_nodes_raw(ids.iter().map(|id| view_node(id, "Entity")).collect())
        .await
        .unwrap();
    let text = |value: serde_json::Value| HashMap::from([(Cow::Borrowed("edge_text"), value)]);
    let mut edges: Vec<EdgeData> = vec![
        // No edge_text: the relationship name is the retrieval text.
        ("pa".into(), "pb".into(), "works_at".into(), HashMap::new()),
        ("pb".into(), "pc".into(), "Lives In".into(), HashMap::new()),
        // edge_text wins over the relationship name.
        (
            "pa".into(),
            "pc".into(),
            "knows".into(),
            text(json!("Alice knows Carol.")),
        ),
        // Non-ASCII edge_text, padded with spaces.
        (
            "pc".into(),
            "pd".into(),
            "studied_at".into(),
            text(json!("  École Normale  ")),
        ),
        // A non-string edge_text does not count: the name decides.
        ("pd".into(), "pa".into(), "mentions".into(), text(json!(7))),
        // A blank edge_text falls back to the name.
        (
            "pa".into(),
            "pd".into(),
            "blank_text".into(),
            text(json!("   ")),
        ),
        // A non-ASCII name that lowercases to ASCII (KELVIN SIGN -> k).
        (
            "pd".into(),
            "pb".into(),
            "\u{212A}elvin".into(),
            HashMap::new(),
        ),
        // Unicode whitespace that Rust's trim strips.
        (
            "pb".into(),
            "pa".into(),
            "padded".into(),
            text(json!("\u{00A0}Padded Text\u{00A0}")),
        ),
        // ASCII control whitespace Rust's trim strips (and the SQL key must
        // strip too: `btrim`'s default trims spaces only).
        (
            "pd".into(),
            "pa".into(),
            "tabbed".into(),
            text(json!("\tTabbed Text\r\n")),
        ),
        // An apostrophe the point id drops.
        ("pc".into(), "pa".into(), "Bob's".into(), HashMap::new()),
    ];
    for i in 0..12 {
        edges.push((
            "pd".into(),
            "pc".into(),
            format!("filler_{i}"),
            HashMap::new(),
        ));
    }
    db.add_edges(&edges).await.unwrap();

    let in_use = [
        "WORKS AT",
        "lives_in",
        "alice knows carol.",
        "école normale",
        "mentions",
        "blank_text",
        "kelvin",
        "padded text",
        "tabbed text",
        "bobs",
    ];
    let unused = ["knows", "7", "ghost", "studied_at"];
    let mut asked = strings(&in_use);
    asked.extend(strings(&unused));
    asked.extend(strings(&["", "   "]));
    let expected: HashSet<uuid::Uuid> = in_use
        .iter()
        .map(|t| EdgeType::deterministic_id(t))
        .collect();

    let got = db.find_edge_type_points_in_use(&asked).await.unwrap();
    assert_eq!(got, expected);
    assert_eq!(
        got,
        cognee_graph::default_edge_type_points_in_use(db, &asked)
            .await
            .unwrap()
    );

    // More texts than edges: pgGraph reads every edge instead of narrowing.
    let mut many = asked.clone();
    many.extend((0..40).map(|i| format!("ghost_{i}")));
    let got_many = db.find_edge_type_points_in_use(&many).await.unwrap();
    assert_eq!(got_many, expected);

    // Only non-ASCII texts: no key is sent, and the non-ASCII edges still are.
    let only_unicode = strings(&["ÉCOLE NORMALE"]);
    assert_eq!(
        db.find_edge_type_points_in_use(&only_unicode)
            .await
            .unwrap(),
        HashSet::from([EdgeType::deterministic_id("école normale")])
    );

    assert!(
        db.find_edge_type_points_in_use(&[])
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        db.find_edge_type_points_in_use(&strings(&["", " \t"]))
            .await
            .unwrap()
            .is_empty()
    );
    db.delete_graph().await.unwrap();
    assert!(
        db.find_edge_type_points_in_use(&asked)
            .await
            .unwrap()
            .is_empty()
    );
}

/// `find_edge_type_points_in_use` follows every change to an edge's point
/// (SDK-2041): an upsert or `update_edge_property` that changes the
/// `edge_text` moves the edge to the new point, an unrelated property update
/// keeps it, and the edge's point goes with the edge. After each step the
/// answer must equal the full-graph default's.
pub async fn test_find_edge_type_points_follows_edge_changes(db: &dyn GraphDBTrait) {
    use cognee_models::EdgeType;
    use std::collections::HashSet;

    let point = |text: &str| EdgeType::deterministic_id(text);
    let asked = strings(&[
        "First text.",
        "Second text.",
        "Third text.",
        "knows",
        "likes",
    ]);
    async fn check(db: &dyn GraphDBTrait, asked: &[String], expected: HashSet<uuid::Uuid>) {
        let got = db.find_edge_type_points_in_use(asked).await.unwrap();
        assert_eq!(got, expected);
        assert_eq!(
            got,
            cognee_graph::default_edge_type_points_in_use(db, asked)
                .await
                .unwrap()
        );
    }

    db.delete_graph().await.unwrap();
    db.add_nodes_raw(
        ["ca", "cb", "cc"]
            .iter()
            .map(|id| view_node(id, "Entity"))
            .collect(),
    )
    .await
    .unwrap();
    let text = |value: &str| HashMap::from([(Cow::Borrowed("edge_text"), json!(value))]);
    db.add_edges(&[
        (
            "ca".into(),
            "cb".into(),
            "knows".into(),
            text("First text."),
        ),
        ("cb".into(), "cc".into(), "likes".into(), HashMap::new()),
    ])
    .await
    .unwrap();
    check(
        db,
        &asked,
        HashSet::from([point("first text."), point("likes")]),
    )
    .await;

    // An upsert of the same edge with another text moves it to that point.
    db.add_edges(&[(
        "ca".into(),
        "cb".into(),
        "knows".into(),
        text("Second text."),
    )])
    .await
    .unwrap();
    check(
        db,
        &asked,
        HashSet::from([point("second text."), point("likes")]),
    )
    .await;

    // So does an `edge_text` update in place.
    db.update_edge_property("ca", "cb", "knows", "edge_text", json!("Third text."))
        .await
        .unwrap();
    check(
        db,
        &asked,
        HashSet::from([point("third text."), point("likes")]),
    )
    .await;

    // Setting `edge_text` on an edge that had none moves it off its name.
    db.update_edge_property("cb", "cc", "likes", "edge_text", json!("First text."))
        .await
        .unwrap();
    check(
        db,
        &asked,
        HashSet::from([point("third text."), point("first text.")]),
    )
    .await;

    // Another property leaves the point where it is.
    db.update_edge_property("ca", "cb", "knows", "feedback_weight", json!(0.9))
        .await
        .unwrap();
    check(
        db,
        &asked,
        HashSet::from([point("third text."), point("first text.")]),
    )
    .await;

    // A deleted edge, and an edge that goes with its endpoint, use nothing.
    db.delete_edge_triples(&[("ca".into(), "cb".into(), "knows".into())])
        .await
        .unwrap();
    check(db, &asked, HashSet::from([point("first text.")])).await;
    db.delete_node("cc").await.unwrap();
    check(db, &asked, HashSet::new()).await;
    db.delete_graph().await.unwrap();
}

/// `get_incident_edges` (SDK-709) returns every stored edge with an endpoint
/// among the ids, once each, in its stored direction, with its properties:
/// what a `delete_nodes` of those ids takes with it. Unknown and repeated ids
/// add nothing, and an edge between two asked ids is not repeated.
pub async fn test_get_incident_edges(db: &dyn GraphDBTrait) {
    use std::collections::BTreeSet;

    db.delete_graph().await.unwrap();
    let ids = ["ia", "ib", "ic", "id", "ie"];
    db.add_nodes_raw(ids.iter().map(|id| view_node(id, "Entity")).collect())
        .await
        .unwrap();
    let text = |value: &str| HashMap::from([(Cow::Borrowed("edge_text"), json!(value))]);
    let edges: Vec<EdgeData> = vec![
        ("ia".into(), "ib".into(), "knows".into(), text("A knows B.")),
        ("ib".into(), "ia".into(), "knows".into(), HashMap::new()),
        ("ic".into(), "ia".into(), "likes".into(), HashMap::new()),
        ("ia".into(), "ia".into(), "self".into(), text("A is A.")),
        ("ic".into(), "id".into(), "far".into(), HashMap::new()),
        ("id".into(), "ie".into(), "farther".into(), HashMap::new()),
    ];
    db.add_edges(&edges).await.unwrap();

    let keys_and_texts =
        |edges: Vec<EdgeData>| -> BTreeSet<(String, String, String, Option<String>)> {
            edges
                .into_iter()
                .map(|(s, t, r, p)| {
                    let edge_text = p
                        .get("edge_text")
                        .and_then(|v| v.as_str())
                        .map(str::to_string);
                    (s, t, r, edge_text)
                })
                .collect()
        };
    // Both endpoints asked (`ia`-`ib` both ways) and a self-loop on `ia`:
    // each still comes back once, in its stored direction.
    let asked = strings(&["ia", "ib", "ia", "ghost"]);
    let got = db.get_incident_edges(&asked).await.unwrap();
    assert_eq!(got.len(), 4, "each edge once: {got:?}");
    assert_eq!(
        keys_and_texts(got),
        BTreeSet::from([
            (
                "ia".into(),
                "ib".into(),
                "knows".into(),
                Some("A knows B.".into())
            ),
            ("ib".into(), "ia".into(), "knows".into(), None),
            ("ic".into(), "ia".into(), "likes".into(), None),
            (
                "ia".into(),
                "ia".into(),
                "self".into(),
                Some("A is A.".into())
            ),
        ])
    );

    let target_only = db.get_incident_edges(&strings(&["ie"])).await.unwrap();
    assert_eq!(
        keys_and_texts(target_only),
        BTreeSet::from([("id".into(), "ie".into(), "farther".into(), None)])
    );
    assert!(db.get_incident_edges(&[]).await.unwrap().is_empty());
    assert!(
        db.get_incident_edges(&strings(&["ghost"]))
            .await
            .unwrap()
            .is_empty()
    );

    // `get_incident_edge_retrieval_texts` (SDK-2041): the distinct non-blank
    // retrieval texts of the same edges, sorted, as a fold of
    // `get_incident_edges` gives them. More edges on two new nodes cover a
    // non-string and a blank `edge_text`, a padded one, an edge with no
    // point, and one text two edges share.
    db.add_nodes_raw(vec![view_node("ig", "Entity"), view_node("ih", "Entity")])
        .await
        .unwrap();
    db.add_edges(&[
        (
            "ig".into(),
            "ih".into(),
            "mentions".into(),
            HashMap::from([(Cow::Borrowed("edge_text"), json!(7))]),
        ),
        ("ih".into(), "ig".into(), "blank".into(), text("   ")),
        (
            "ig".into(),
            "ia".into(),
            "padded".into(),
            text("  A knows B.  "),
        ),
        ("ih".into(), "ih".into(), " ".into(), HashMap::new()),
    ])
    .await
    .unwrap();
    for asked in [
        strings(&["ia", "ib", "ia", "ghost"]),
        strings(&["ig", "ih"]),
        strings(&["ie"]),
        strings(&["ghost"]),
        Vec::new(),
    ] {
        let folded: BTreeSet<String> = db
            .get_incident_edges(&asked)
            .await
            .unwrap()
            .iter()
            .map(|(_, _, r, p)| cognee_graph::stored_edge_retrieval_text(r, p))
            .filter(|text| !text.is_empty())
            .collect();
        assert_eq!(
            db.get_incident_edge_retrieval_texts(&asked).await.unwrap(),
            folded.into_iter().collect::<Vec<_>>(),
            "{asked:?}"
        );
    }
    assert_eq!(
        db.get_incident_edge_retrieval_texts(&strings(&["ig", "ih"]))
            .await
            .unwrap(),
        strings(&["A knows B.", "blank", "mentions"])
    );
    db.delete_graph().await.unwrap();
}

/// `get_degree_one_nodes` keeps the nodes of the asked type that are an
/// endpoint of exactly one edge, in either direction, and agrees with the
/// full-graph trait default (SDK-2018). Covers out-only and in-only leaves,
/// two parallel edges, a self-loop (degree two), an edgeless node, a hub, a
/// degree-one node of another type, a type that needs escaping, and a node
/// whose degree drops to one when a neighbour is deleted.
pub async fn test_get_degree_one_nodes_matches_default(db: &dyn GraphDBTrait) {
    async fn check(db: &dyn GraphDBTrait, node_type: &str, expected: &[&str]) {
        let by_id = |mut nodes: Vec<cognee_graph::GraphNode>| {
            nodes.sort_by(|a, b| a.0.cmp(&b.0));
            nodes
        };
        let native = by_id(db.get_degree_one_nodes(node_type).await.unwrap());
        let default = by_id(
            cognee_graph::default_degree_one_nodes(db, node_type)
                .await
                .unwrap(),
        );
        assert_eq!(native, default, "type {node_type:?}");
        let ids: Vec<&str> = native.iter().map(|(id, _)| id.as_str()).collect();
        assert_eq!(ids, expected, "type {node_type:?}");
    }

    db.delete_graph().await.unwrap();
    let nodes = [
        ("chunk", "DocumentChunk"),
        ("e_leaf", "Entity"),
        ("e_in", "Entity"),
        ("e_two", "Entity"),
        ("e_inout", "Entity"),
        ("e_loop", "Entity"),
        ("e_lonely", "Entity"),
        ("e_hub", "Entity"),
        ("t1", "EntityType"),
        ("t_leaf", "EntityType"),
        ("t_alone", "EntityType"),
        ("h1", "Other"),
        ("h2", "Other"),
        ("h3", "Other"),
        ("x_leaf", "Other"),
        ("quoted", "O'Brien \\ type"),
    ];
    db.add_nodes_raw(nodes.iter().map(|(id, t)| view_node(id, t)).collect())
        .await
        .unwrap();
    let edge =
        |s: &str, t: &str, r: &str| -> EdgeData { (s.into(), t.into(), r.into(), HashMap::new()) };
    db.add_edges(&[
        // Out-only leaf.
        edge("e_leaf", "t1", "is_a"),
        // In-only leaf.
        edge("chunk", "e_in", "contains"),
        // Two parallel edges: degree two.
        edge("e_two", "t1", "is_a"),
        edge("e_two", "t1", "also_a"),
        // One in, one out: degree two; its type has degree one.
        edge("chunk", "e_inout", "contains"),
        edge("e_inout", "t_leaf", "is_a"),
        // A self-loop alone: degree two.
        edge("e_loop", "e_loop", "self"),
        // A hub.
        edge("chunk", "e_hub", "contains"),
        edge("e_hub", "h1", "r"),
        edge("e_hub", "h2", "r"),
        edge("h3", "e_hub", "r"),
        edge("e_hub", "t1", "is_a"),
        // A degree-one node of another type, and one whose type needs
        // escaping.
        edge("x_leaf", "chunk", "r"),
        edge("chunk", "quoted", "r"),
    ])
    .await
    .unwrap();

    check(db, "Entity", &["e_in", "e_leaf"]).await;
    check(db, "EntityType", &["t_leaf"]).await;
    check(db, "Other", &["h1", "h2", "h3", "x_leaf"]).await;
    check(db, "O'Brien \\ type", &["quoted"]).await;
    check(db, "DocumentChunk", &[]).await;
    check(db, "Missing", &[]).await;

    // Deleting `t_leaf` drops `e_inout` to degree one.
    db.delete_node("t_leaf").await.unwrap();
    check(db, "Entity", &["e_in", "e_inout", "e_leaf"]).await;
    check(db, "EntityType", &[]).await;

    db.delete_graph().await.unwrap();
    check(db, "Entity", &[]).await;
}

// -- hub reads (SDK-2075) -----------------------------------------------------

/// Python's `_hub_graph` (`test_graph_bounded_reads_contract.py`): a hub with
/// twelve neighbours (`o0..o11`, edges both ways round), edges among some
/// neighbours, an edge touching neither (`o12 -> o13`), plus a self-loop and
/// an `is_a` edge to a type node on the hub and an `is_a` edge on `o0`.
async fn hub_graph(db: &dyn GraphDBTrait) {
    db.delete_graph().await.unwrap();
    let mut nodes = vec![view_node("hub", "Entity"), view_node("kind", "EntityType")];
    nodes.extend((0..14).map(|index| view_node(&format!("o{index}"), "Entity")));
    db.add_nodes_raw(nodes).await.unwrap();
    let text = |value: &str| HashMap::from([(Cow::Borrowed("edge_text"), json!(value))]);
    let mut edges: Vec<EdgeData> = (0..12)
        .map(|index| {
            let other = format!("o{index}");
            let (source, target) = if index % 2 == 1 {
                ("hub".to_string(), other)
            } else {
                (other, "hub".to_string())
            };
            let sentence = format!("{source} knows {target}.");
            (source, target, "knows".to_string(), text(&sentence))
        })
        .collect();
    edges.extend([
        (
            "o0".into(),
            "o1".into(),
            "near".into(),
            text("o0 is near o1."),
        ),
        ("o2".into(), "o3".into(), "near".into(), HashMap::new()),
        ("o12".into(), "o13".into(), "far".into(), HashMap::new()),
        ("hub".into(), "hub".into(), "self".into(), HashMap::new()),
        ("hub".into(), "kind".into(), "is_a".into(), HashMap::new()),
        ("o0".into(), "kind".into(), "is_a".into(), HashMap::new()),
    ]);
    db.add_edges(&edges).await.unwrap();
}

/// Nodes and edges in a canonical order, properties as JSON, so two reads of
/// the same subgraph compare equal whatever order a backend returns them in.
fn canonical_subgraph(
    (nodes, edges): (Vec<cognee_graph::GraphNode>, Vec<EdgeData>),
) -> (Vec<String>, Vec<String>) {
    let mut nodes: Vec<String> = nodes
        .into_iter()
        .map(|(id, data)| {
            let data: std::collections::BTreeMap<String, serde_json::Value> = data
                .into_iter()
                .map(|(key, value)| (key.into_owned(), value))
                .collect();
            json!([id, data]).to_string()
        })
        .collect();
    nodes.sort();
    let mut edges: Vec<String> = edges
        .into_iter()
        .map(|(source, target, relationship, properties)| {
            let properties: std::collections::BTreeMap<String, serde_json::Value> = properties
                .into_iter()
                .map(|(key, value)| (key.into_owned(), value))
                .collect();
            json!([source, target, relationship, properties]).to_string()
        })
        .collect();
    edges.sort();
    (nodes, edges)
}

fn edge_ends(edges: &[EdgeData]) -> Vec<(String, String, String)> {
    let mut ends: Vec<_> = edges
        .iter()
        .map(|(s, t, r, _)| (s.clone(), t.clone(), r.clone()))
        .collect();
    ends.sort();
    ends
}

/// `count_relations` stops where it is told and agrees with the default
/// (Python `test_counting_relations_stops_where_it_is_told_and_agrees_with_the_default`).
/// The hub has twelve `knows` edges, a self-loop (counted once) and an
/// `is_a` edge: fourteen.
pub async fn test_count_relations_matches_default(db: &dyn GraphDBTrait) {
    hub_graph(db).await;
    let ids = strings(&["hub", "o0", "o13", "not-in-the-graph", "hub"]);

    for at_most in [0, 5, 12, 14, 100] {
        let native = db.count_relations(&ids, at_most).await.unwrap();
        let default = cognee_graph::default_count_relations(db, &ids, at_most)
            .await
            .unwrap();
        assert_eq!(native, default, "at_most {at_most}");
    }
    assert_eq!(
        db.count_relations(&ids, 5).await.unwrap(),
        HashMap::from([
            ("hub".to_string(), 5),
            ("o0".to_string(), 3),
            ("o13".to_string(), 1),
            ("not-in-the-graph".to_string(), 0),
        ])
    );
    assert_eq!(
        db.count_relations(&strings(&["hub"]), 100).await.unwrap(),
        HashMap::from([("hub".to_string(), 14)])
    );
    assert!(db.count_relations(&[], 5).await.unwrap().is_empty());
    db.delete_graph().await.unwrap();
}

/// `get_edges_between` agrees with the default on the same graph (Python
/// `test_edges_between_two_sets_agree_with_the_default`).
pub async fn test_get_edges_between_matches_default(db: &dyn GraphDBTrait) {
    hub_graph(db).await;
    let nearest = strings(&["o0", "o1", "o3", "o13"]);
    let with_ghost = strings(&["o0", "o1", "o3", "o13", "not-in-the-graph"]);

    let cases: Vec<(Vec<String>, Vec<String>)> = vec![
        (strings(&["hub"]), with_ghost),
        (nearest.clone(), nearest.clone()),
        (strings(&["o0", "o1"]), strings(&["hub", "o1"])),
        (strings(&["hub"]), strings(&["hub"])),
        (strings(&["hub"]), strings(&["kind"])),
        (strings(&["hub"]), vec![]),
        (vec![], strings(&["hub"])),
    ];
    for (first, second) in cases {
        let native = db.get_edges_between(&first, &second).await.unwrap();
        let default = cognee_graph::default_edges_between(db, &first, &second)
            .await
            .unwrap();
        assert_eq!(
            canonical_subgraph(native),
            canonical_subgraph(default),
            "{first:?} / {second:?}"
        );
    }

    let (nodes, edges) = db
        .get_edges_between(&strings(&["hub"]), &nearest)
        .await
        .unwrap();
    assert_eq!(
        edge_ends(&edges),
        vec![
            ("hub".into(), "o1".into(), "knows".into()),
            ("hub".into(), "o3".into(), "knows".into()),
            ("o0".into(), "hub".into(), "knows".into()),
        ]
    );
    let mut ids: Vec<String> = nodes.into_iter().map(|(id, _)| id).collect();
    ids.sort();
    assert_eq!(ids, strings(&["hub", "o0", "o1", "o3"]));
    db.delete_graph().await.unwrap();
}

/// `get_neighborhood_by_edge_types` agrees with the default: the seeds, the
/// nodes one edge of the asked types away, and every edge among them; no
/// types is the whole one-hop neighbourhood.
pub async fn test_get_neighborhood_by_edge_types_matches_default(db: &dyn GraphDBTrait) {
    hub_graph(db).await;
    let is_a = strings(&["is_a"]);
    let cases: Vec<(Vec<String>, Vec<String>)> = vec![
        (strings(&["hub"]), is_a.clone()),
        (strings(&["hub", "o0"]), is_a.clone()),
        (strings(&["o5", "not-in-the-graph"]), is_a.clone()),
        (strings(&["o0"]), strings(&["near", "is_a"])),
        (strings(&["o2"]), vec![]),
        (vec![], is_a.clone()),
    ];
    for (seeds, types) in cases {
        let native = db
            .get_neighborhood_by_edge_types(&seeds, &types)
            .await
            .unwrap();
        let default = cognee_graph::default_neighborhood_by_edge_types(db, &seeds, &types)
            .await
            .unwrap();
        assert_eq!(
            canonical_subgraph(native),
            canonical_subgraph(default),
            "{seeds:?} / {types:?}"
        );
    }

    // The hub's type edge, its self-loop (an edge between two members) and
    // nothing of its twelve relations.
    let (nodes, edges) = db
        .get_neighborhood_by_edge_types(&strings(&["hub"]), &is_a)
        .await
        .unwrap();
    assert_eq!(
        edge_ends(&edges),
        vec![
            ("hub".into(), "hub".into(), "self".into()),
            ("hub".into(), "kind".into(), "is_a".into()),
        ]
    );
    let mut ids: Vec<String> = nodes.into_iter().map(|(id, _)| id).collect();
    ids.sort();
    assert_eq!(ids, strings(&["hub", "kind"]));

    // Without types it is the one-hop neighbourhood.
    let whole = db
        .get_neighborhood_by_edge_types(&strings(&["o2"]), &[])
        .await
        .unwrap();
    let one_hop = db.get_neighborhood(&strings(&["o2"]), 1).await.unwrap();
    assert_eq!(canonical_subgraph(whole), canonical_subgraph(one_hop));
    db.delete_graph().await.unwrap();
}
