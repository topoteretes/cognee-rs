#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code — panics are acceptable failures"
)]
//! Ticket test 9 of SDK-1694 (stage O6): deleting a document removes the
//! entity types and `is_a` edges only it declared, through the real cognify
//! path and the real delete service.
//!
//! Python removes an EntityType with its last owning document
//! (`get_data_related_nodes`: a node row no other document's row names).
//! Since O6 Rust writes one ledger row per declaring document and no
//! nil-`data_id` row beside them, so the same rule applies; an `is_a` edge is
//! counted by its triple, so the edge goes with the last document that
//! declared that pair even when the entity and the type both stay.
//!
//! A database written before O6 holds nil rows instead. They are still
//! claims: its types stay until their dataset is deleted, as before.
//!
//! Cognify no longer writes `EdgeType` points (SDK-2041, Python SDK-1613); the
//! delete still frees the ones a store an earlier release wrote holds, so
//! [`cognified`] seeds them (one per retrieval text the ledger claims).
//!
//! Offline throughout — see `rollback_harness`.

use crate::rollback_harness;
use crate::token_graph_llm;

use std::collections::BTreeSet;
use std::sync::Arc;

use cognee_database::ops::graph_storage::{upsert_edges, upsert_nodes};
use cognee_database::{DeleteDb, GraphEdge, GraphNode};
use cognee_delete::{DeleteMode, DeleteRequest, DeleteResult, DeleteScope, DeleteService};
use cognee_graph::GraphDBTrait;
use cognee_models::{EdgeType, Entity, EntityType};
use cognee_vector::VectorDB;
use rollback_harness::{Harness, extraction_config};
use sea_orm::ConnectionTrait;
use serde_json::{Value, json};
use token_graph_llm::TypesLlm;
use uuid::Uuid;

/// Two documents, cognified in one run, with the legacy `EdgeType` points a
/// release before SDK-2041 would have written for their edges.
async fn cognified(first: &str, second: &str) -> (Harness, Uuid, Uuid) {
    let mut harness = Harness::new().await;
    let a = harness.add_file(first).await;
    let b = harness.add_file(second).await;
    harness
        .run_over(&extraction_config(), &[a, b], Arc::new(TypesLlm))
        .await
        .expect("cognify succeeds");
    assert!(
        !harness
            .vector_db
            .all_points()
            .contains_key("EdgeType_relationship_name"),
        "edges are not embedded"
    );
    harness
        .seed_legacy_edge_type_points(harness.claimed_edge_texts().await)
        .await;
    (harness, a, b)
}

/// Delete `data_id` from the harness's dataset, checking that the preview
/// predicted the graph edges the delete reports (SDK-1565), and return the
/// result.
async fn delete(harness: &Harness, data_id: Uuid, mode: DeleteMode) -> DeleteResult {
    let service = DeleteService::new(
        Arc::clone(&harness.storage),
        harness.db.clone() as Arc<dyn DeleteDb>,
    )
    .with_graph_db(Arc::clone(&harness.graph_db) as Arc<dyn GraphDBTrait>)
    .with_vector_db(Arc::clone(&harness.vector_db) as Arc<dyn VectorDB>);
    let request = DeleteRequest {
        scope: DeleteScope::DataInDataset {
            dataset_id: harness.dataset_id,
            data_id,
            delete_dataset_if_empty: false,
        },
        mode,
        memory_only: false,
    };
    let preview = service.preview(&request).await.expect("preview succeeds");
    let result = service.execute(&request).await.expect("delete succeeds");
    assert_eq!(
        preview.graph_edges_to_delete, result.deleted_graph_edges,
        "the preview predicts the graph edges the delete removes"
    );
    result
}

/// How many edges the graph holds.
async fn graph_edge_count(harness: &Harness) -> usize {
    harness.graph_db.get_graph_data().await.unwrap().1.len()
}

fn type_id(name: &str) -> Uuid {
    EntityType::id_for(name)
}

/// The graph's `is_a` edges, by entity and type name.
async fn is_a_edges(harness: &Harness) -> BTreeSet<(Uuid, Uuid)> {
    let (_, edges) = harness.graph_db.get_graph_data().await.unwrap();
    edges
        .into_iter()
        .filter(|(_, _, relationship, _)| relationship == "is_a")
        .map(|(source, target, _, _)| {
            (
                Uuid::parse_str(&source).unwrap(),
                Uuid::parse_str(&target).unwrap(),
            )
        })
        .collect()
}

async fn has_node(harness: &Harness, id: Uuid) -> bool {
    harness.graph_db.has_node(&id.to_string()).await.unwrap()
}

fn has_point(harness: &Harness, data_type: &str, field: &str, id: Uuid) -> bool {
    harness
        .vector_db
        .get_payload(data_type, field, id)
        .is_some()
}

fn has_edge_type_point(harness: &Harness, text: &str) -> bool {
    has_point(
        harness,
        "EdgeType",
        "relationship_name",
        EdgeType::deterministic_id(text),
    )
}

/// The ledger rows naming the node `slug`, by `data_id`.
async fn node_owners(harness: &Harness, slug: Uuid) -> BTreeSet<Uuid> {
    harness
        .ledger_nodes()
        .await
        .into_iter()
        .filter(|row| row.slug == slug)
        .map(|row| row.data_id)
        .collect()
}

/// The ledger rows of the edge `source -is_a-> target`, by `data_id`.
async fn is_a_owners(harness: &Harness, source: Uuid, target: Uuid) -> BTreeSet<Uuid> {
    harness
        .ledger_edges()
        .await
        .into_iter()
        .filter(|row| {
            row.source_node_id == source
                && row.destination_node_id == target
                && row.relationship_name == "is_a"
        })
        .map(|row| row.data_id)
        .collect()
}

/// Ticket test 9: doc A types Apple as a company, doc B as a fruit (ticket
/// test 1, one chunk each). Deleting B keeps Apple and its company type and
/// removes the fruit type — its node, its vector point, its rows — and the
/// `is_a` edge to it with its `EdgeType` point, soft or hard. In hard mode the
/// degree-one sweep keeps `company`, which doc A still declares although only
/// Apple's `is_a` edge reaches it.
#[tokio::test]
async fn deleting_a_document_removes_the_type_only_it_declared() {
    for mode in [DeleteMode::Soft, DeleteMode::Hard] {
        let (harness, a, b) = cognified("Apple:Company", "Apple:Fruit").await;
        let apple = Entity::id_for("Apple");
        let (company, fruit) = (type_id("company"), type_id("fruit"));
        assert_eq!(
            is_a_edges(&harness).await,
            BTreeSet::from([(apple, company), (apple, fruit)]),
            "{mode:?}: Apple carries both documents' types"
        );
        assert_eq!(node_owners(&harness, company).await, BTreeSet::from([a]));
        assert_eq!(node_owners(&harness, fruit).await, BTreeSet::from([b]));
        assert_eq!(
            is_a_owners(&harness, apple, fruit).await,
            BTreeSet::from([b])
        );
        assert!(has_edge_type_point(&harness, "apple is a fruit."));

        delete(&harness, b, mode.clone()).await;

        assert!(has_node(&harness, apple).await, "{mode:?}: Apple stays");
        assert!(
            has_node(&harness, company).await,
            "{mode:?}: so does company"
        );
        assert!(has_point(&harness, "EntityType", "name", company));
        assert!(!has_node(&harness, fruit).await, "{mode:?}: fruit goes");
        assert!(!has_point(&harness, "EntityType", "name", fruit));
        assert!(node_owners(&harness, fruit).await.is_empty());
        assert_eq!(
            is_a_edges(&harness).await,
            BTreeSet::from([(apple, company)]),
            "{mode:?}"
        );
        assert!(is_a_owners(&harness, apple, fruit).await.is_empty());
        assert!(!has_edge_type_point(&harness, "apple is a fruit."));
        assert!(has_edge_type_point(&harness, "apple is a company."));

        // The last document takes everything with it.
        delete(&harness, a, mode.clone()).await;
        let (nodes, edges) = harness.graph_db.get_graph_data().await.unwrap();
        assert!(nodes.is_empty(), "{mode:?}: {nodes:?}");
        assert!(edges.is_empty(), "{mode:?}: {edges:?}");
        assert!(harness.ledger_nodes().await.is_empty());
        assert!(harness.ledger_edges().await.is_empty());
        assert_eq!(harness.vector_point_count().await, 0, "{mode:?}");
    }
}

/// The type stays when another document still declares it for another
/// entity, but Apple's `is_a` edge to it goes with the only document that
/// declared that pair, although both its ends stay — and so does the edge's
/// `EdgeType` point, while Pear's stays.
#[tokio::test]
async fn an_is_a_edge_goes_with_its_last_declaring_document() {
    for mode in [DeleteMode::Soft, DeleteMode::Hard] {
        let (harness, a, b) = cognified("Apple:Company Pear:Fruit", "Apple:Fruit").await;
        let (apple, pear) = (Entity::id_for("Apple"), Entity::id_for("Pear"));
        let (company, fruit) = (type_id("company"), type_id("fruit"));
        assert_eq!(node_owners(&harness, fruit).await, BTreeSet::from([a, b]));

        delete(&harness, b, mode.clone()).await;

        assert!(has_node(&harness, apple).await && has_node(&harness, fruit).await);
        assert_eq!(node_owners(&harness, fruit).await, BTreeSet::from([a]));
        assert_eq!(
            is_a_edges(&harness).await,
            BTreeSet::from([(apple, company), (pear, fruit)]),
            "{mode:?}: Apple is no longer a fruit"
        );
        assert!(!has_edge_type_point(&harness, "apple is a fruit."));
        assert!(has_edge_type_point(&harness, "pear is a fruit."));
        assert!(has_point(&harness, "EntityType", "name", fruit));
    }
}

/// Turn the ledger into the shape a database written before SDK-1694 O6
/// has: every EntityType and structural edge (`is_a`, `contains`,
/// `is_part_of`, `made_from`) owned by one nil-`data_id` row — instead of one
/// row per document (before O5a), or beside them (`keep_document_rows`: a
/// database written between O5a and O6, or a pre-O5a one whose documents
/// were cognified again).
async fn make_legacy(harness: &Harness, keep_document_rows: bool) {
    let structural = |row: &GraphEdge| {
        ["is_a", "is_part_of", "made_from", "contains"]
            .contains(&row.label.as_deref().unwrap_or(&row.relationship_name))
            && row.slug
                == Uuid::new_v5(
                    &Uuid::NAMESPACE_OID,
                    row.relationship_name
                        .to_lowercase()
                        .replace(' ', "_")
                        .replace('\'', "")
                        .as_bytes(),
                )
    };
    let types: Vec<GraphNode> = harness
        .ledger_nodes()
        .await
        .into_iter()
        .filter(|row| row.node_type == "EntityType")
        .collect();
    let edges: Vec<GraphEdge> = harness
        .ledger_edges()
        .await
        .into_iter()
        .filter(structural)
        .collect();
    assert!(!types.is_empty() && !edges.is_empty());
    let removed: Vec<(&str, Uuid)> = if keep_document_rows {
        Vec::new()
    } else {
        types
            .iter()
            .map(|row| ("nodes", row.id))
            .chain(edges.iter().map(|row| ("edges", row.id)))
            .collect()
    };
    for (table, id) in removed {
        harness
            .db
            .execute_unprepared(&format!("DELETE FROM {table} WHERE id = '{}'", id.simple()))
            .await
            .unwrap();
    }
    let mut nil_types: Vec<GraphNode> = Vec::new();
    for row in types {
        if nil_types.iter().all(|nil| nil.slug != row.slug) {
            nil_types.push(GraphNode {
                id: Uuid::new_v4(),
                data_id: Uuid::nil(),
                ..row
            });
        }
    }
    let mut nil_edges: Vec<GraphEdge> = Vec::new();
    for row in edges {
        let key = (
            row.source_node_id,
            row.destination_node_id,
            row.relationship_name.clone(),
        );
        if nil_edges.iter().all(|nil| {
            (
                nil.source_node_id,
                nil.destination_node_id,
                nil.relationship_name.clone(),
            ) != key
        }) {
            nil_edges.push(GraphEdge {
                id: Uuid::new_v4(),
                data_id: Uuid::nil(),
                ..row
            });
        }
    }
    upsert_nodes(&harness.db, &nil_types).await.unwrap();
    upsert_edges(&harness.db, &nil_edges).await.unwrap();
}

/// A database written before O6 (a legacy-shaped ledger): its nil rows are
/// still claims. Deleting doc B keeps the fruit type it alone declared —
/// whether or not B's own row stands beside the nil row — while B's chunk
/// and its structural rows go as before (through the chunk's ownership).
#[tokio::test]
async fn a_legacy_ledger_keeps_its_types_as_claimed() {
    for keep_document_rows in [false, true] {
        let (harness, _a, b) = cognified("Apple:Company", "Apple:Fruit").await;
        let fruit = type_id("fruit");
        let chunk_b: Vec<Uuid> = harness
            .ledger_nodes()
            .await
            .into_iter()
            .filter(|row| row.data_id == b && row.node_type == "DocumentChunk")
            .map(|row| row.slug)
            .collect();
        assert_eq!(chunk_b.len(), 1);
        make_legacy(&harness, keep_document_rows).await;
        let mut before = BTreeSet::from([Uuid::nil()]);
        if keep_document_rows {
            before.insert(b);
        }
        assert_eq!(node_owners(&harness, fruit).await, before);

        delete(&harness, b, DeleteMode::Soft).await;

        assert!(
            has_node(&harness, fruit).await,
            "keep_document_rows {keep_document_rows}: the nil row keeps fruit"
        );
        assert!(has_point(&harness, "EntityType", "name", fruit));
        assert_eq!(
            node_owners(&harness, fruit).await,
            BTreeSet::from([Uuid::nil()])
        );
        assert!(!has_node(&harness, chunk_b[0]).await);
        let left: Vec<GraphEdge> = harness
            .ledger_edges()
            .await
            .into_iter()
            .filter(|row| row.source_node_id == chunk_b[0])
            .collect();
        assert!(
            left.is_empty(),
            "B's chunk's structural rows went: {left:?}"
        );
    }
}

/// Two documents, each cognified in a run of its own: A first, then B, with
/// the legacy `EdgeType` points seeded as in [`cognified`].
async fn cognified_in_two_runs(first: &str, second: &str) -> (Harness, Uuid, Uuid) {
    let mut harness = Harness::new().await;
    let a = harness.add_file(first).await;
    let b = harness.add_file(second).await;
    for data in [a, b] {
        harness
            .run_over(&extraction_config(), &[data], Arc::new(TypesLlm))
            .await
            .expect("cognify succeeds");
    }
    harness
        .seed_legacy_edge_type_points(harness.claimed_edge_texts().await)
        .await;
    (harness, a, b)
}

/// The graph's edges named `relationship`, by endpoints.
async fn edges_named(harness: &Harness, relationship: &str) -> BTreeSet<(Uuid, Uuid)> {
    let (_, edges) = harness.graph_db.get_graph_data().await.unwrap();
    edges
        .into_iter()
        .filter(|(_, _, name, _)| name == relationship)
        .map(|(source, target, _, _)| {
            (
                Uuid::parse_str(&source).unwrap(),
                Uuid::parse_str(&target).unwrap(),
            )
        })
        .collect()
}

/// Review finding 1: a ledger Python wrote keeps one row per edge, its first
/// writer's (`upsert_edges` keys it without the `data_id`). Docs A and B both
/// declare Apple a company, but only A's row is left. Deleting A must not
/// take the edge B still declares, nor its `EdgeType` point: such a row says
/// nothing about who else holds the edge, so only a deleted endpoint removes
/// it.
#[tokio::test]
async fn a_first_writer_ledger_row_never_removes_an_edge_directly() {
    let (harness, a, _b) = cognified("Apple:Company", "Apple:Company Pear:Fruit").await;
    let (apple, company) = (Entity::id_for("Apple"), type_id("company"));
    let rows: Vec<GraphEdge> = harness
        .ledger_edges()
        .await
        .into_iter()
        .filter(|row| {
            row.source_node_id == apple
                && row.destination_node_id == company
                && row.relationship_name == "is_a"
        })
        .collect();
    assert_eq!(rows.len(), 2, "both documents' rows: {rows:?}");
    for row in &rows {
        harness
            .db
            .execute_unprepared(&format!(
                "DELETE FROM edges WHERE id = '{}'",
                row.id.simple()
            ))
            .await
            .unwrap();
    }
    // Python's row: A's, keyed on the edge alone and labelled with its name.
    let first = rows.iter().find(|row| row.data_id == a).unwrap().clone();
    let python_id = Uuid::new_v5(
        &Uuid::NAMESPACE_OID,
        format!(
            "None{}{}{}is_a{}",
            first.user_id, first.dataset_id, apple, company
        )
        .as_bytes(),
    );
    upsert_edges(
        &harness.db,
        &[GraphEdge {
            id: python_id,
            label: Some("is_a".to_string()),
            ..first
        }],
    )
    .await
    .unwrap();

    delete(&harness, a, DeleteMode::Soft).await;

    assert!(
        is_a_edges(&harness).await.contains(&(apple, company)),
        "B's Apple keeps its company type"
    );
    assert!(has_edge_type_point(&harness, "apple is a company."));
}

/// Review finding 2: a run sweep removes the `is_a` edge its run's document
/// alone declared, with its `EdgeType` point, although Apple and `fruit` stay
/// (doc A, an earlier run, keeps both). Before, the point went and the edge
/// stayed, with no row.
#[tokio::test]
async fn a_run_sweep_removes_the_is_a_edge_its_document_alone_declared() {
    use cognee_delete::{RunSweeper, SweepScope};
    let (harness, _a, b) = cognified_in_two_runs("Apple:Company Pear:Fruit", "Apple:Fruit").await;
    let (apple, pear, fruit) = (
        Entity::id_for("Apple"),
        Entity::id_for("Pear"),
        type_id("fruit"),
    );
    assert!(is_a_edges(&harness).await.contains(&(apple, fruit)));
    let run_b = harness
        .ledger_edges()
        .await
        .into_iter()
        .find(|row| row.data_id == b)
        .and_then(|row| row.pipeline_run_id)
        .unwrap();

    RunSweeper::new(
        harness.db.clone(),
        Arc::clone(&harness.graph_db) as Arc<dyn GraphDBTrait>,
        Arc::clone(&harness.vector_db) as Arc<dyn VectorDB>,
    )
    .sweep(&SweepScope::whole_run(run_b, harness.dataset_id))
    .await
    .unwrap();

    assert!(has_node(&harness, apple).await && has_node(&harness, fruit).await);
    assert_eq!(
        is_a_edges(&harness).await,
        BTreeSet::from([(apple, type_id("company")), (pear, fruit)])
    );
    assert!(!has_edge_type_point(&harness, "apple is a fruit."));
    assert!(has_edge_type_point(&harness, "pear is a fruit."));
}

/// Review finding 3: a semantic edge goes with the last document that
/// produced it, even when both its entities stay — as Python's
/// graph-provenance delete removes every edge whose last source ref goes —
/// in a data delete and in a run sweep. Doc B names Alice and Bob too, but
/// only doc A says Alice knows Bob.
#[tokio::test]
async fn a_semantic_edge_goes_with_its_last_producing_document() {
    use cognee_delete::{RunSweeper, SweepScope};
    let (alice, bob) = (Entity::id_for("Alice"), Entity::id_for("Bob"));
    for sweep in [false, true] {
        let (harness, _b, a) = cognified_in_two_runs(
            "Alice:Person Bob:Person",
            "Alice:Person Bob:Person Alice~knows~Bob",
        )
        .await;
        assert_eq!(
            edges_named(&harness, "knows").await,
            BTreeSet::from([(alice, bob)])
        );
        let before = graph_edge_count(&harness).await;
        let removed = if sweep {
            let run_a = harness
                .ledger_edges()
                .await
                .into_iter()
                .find(|row| row.data_id == a)
                .and_then(|row| row.pipeline_run_id)
                .unwrap();
            RunSweeper::new(
                harness.db.clone(),
                Arc::clone(&harness.graph_db) as Arc<dyn GraphDBTrait>,
                Arc::clone(&harness.vector_db) as Arc<dyn VectorDB>,
            )
            .sweep(&SweepScope::whole_run(run_a, harness.dataset_id))
            .await
            .unwrap()
            .graph_edges_deleted
        } else {
            delete(&harness, a, DeleteMode::Soft)
                .await
                .deleted_graph_edges
        };
        // SDK-1565: the reported count is what left the graph — `knows` and
        // the edges cascading with A's own nodes — and never 0 here.
        assert!(removed > 0, "sweep {sweep}");
        assert_eq!(
            before - graph_edge_count(&harness).await,
            removed,
            "sweep {sweep}: the count is what left the graph"
        );
        assert!(has_node(&harness, alice).await && has_node(&harness, bob).await);
        assert!(
            edges_named(&harness, "knows").await.is_empty(),
            "sweep {sweep}: the edge only A produced goes"
        );
        assert!(
            harness
                .ledger_edges()
                .await
                .iter()
                .all(|row| row.label.as_deref() != Some("knows")),
            "and so do its rows"
        );
    }
}

/// Review finding 4: a document whose only entity has no type of its own
/// (Apple, typed by doc A) does not claim A's type. Graph building records
/// its producer set, so the set's not naming `company` means another
/// document declared it — whatever else the set holds. Before, a set with no
/// type in it counted as hand-built, and doc B got rows for `company` and
/// `apple is_a company`, which kept both after A's delete.
#[tokio::test]
async fn a_typeless_document_does_not_claim_another_documents_type() {
    let (harness, a, b) = cognified("Apple:Company", "Apple:Untyped").await;
    let (apple, company) = (Entity::id_for("Apple"), type_id("company"));
    assert_eq!(node_owners(&harness, company).await, BTreeSet::from([a]));
    assert_eq!(
        is_a_owners(&harness, apple, company).await,
        BTreeSet::from([a])
    );
    assert!(node_owners(&harness, apple).await.contains(&b));

    delete(&harness, a, DeleteMode::Soft).await;

    assert!(has_node(&harness, apple).await, "B keeps Apple");
    assert!(!has_node(&harness, company).await, "company goes with A");
    assert!(is_a_edges(&harness).await.is_empty());
}

/// Review finding 5: doc A's save fails after the run merged its graph, so
/// doc B's group carries A's `company` type to the graph store. Under
/// `failed_items` A is swept; no graph node may be left that no ledger row
/// names (before O6 the type's nil row named it), so `company` either goes or
/// is held by a row of B, which wrote it, and goes with B.
#[tokio::test]
async fn a_type_a_failed_document_declared_never_outlives_every_row() {
    use cognee_cognify::RollbackScope;
    for before_its_rows in [true, false] {
        let mut harness = Harness::new().await;
        let a = harness.add_file("Apple:Company").await;
        let b = harness.add_file("Apple:Fruit").await;
        if before_its_rows {
            // A's ledger write fails, so its save stops before any row or graph
            // node is written, and B's group is the first to write `company`.
            harness
                .db
                .execute_unprepared(&format!(
                    "CREATE TRIGGER fail_a BEFORE INSERT ON nodes \
                 WHEN NEW.data_id = '{}' BEGIN SELECT RAISE(ABORT, 'ledger down for A'); END",
                    a.simple()
                ))
                .await
                .unwrap();
        } else {
            // A's save fails after its rows and graph nodes, while indexing.
            harness
                .vector_db
                .set_index_error_for_point(a, "the vector store is down for document A");
        }
        let config = extraction_config().with_rollback_scope(RollbackScope::FailedItems);
        let outcome = harness.run_over(&config, &[a, b], Arc::new(TypesLlm)).await;
        assert!(outcome.is_err(), "A's failure errors the run");
        let company = type_id("company");
        let owners = node_owners(&harness, company).await;
        println!(
            "company in graph {} owners {owners:?} (a={a}, b={b})",
            has_node(&harness, company).await
        );
        assert!(
            !has_node(&harness, company).await || owners.iter().any(|data| !data.is_nil()),
            "company is in the graph with no row: {owners:?}"
        );

        delete(&harness, b, DeleteMode::Soft).await;
        let (nodes, _) = harness.graph_db.get_graph_data().await.unwrap();
        assert!(
            nodes.is_empty(),
            "before_its_rows {before_its_rows}: nothing outlives both documents: {nodes:?}"
        );
    }
}

// ── SDK-1694 O9: the hard delete's degree-one sweep keeps claimed nodes ─────

/// `Fruit` is a subclass of `Food`, `Company` of `Organization`.
const ONTOLOGY: &str = r#"@prefix owl: <http://www.w3.org/2002/07/owl#> .
@prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
@prefix : <http://test.cognee.ai/ontology#> .

:Food a owl:Class ; rdfs:label "Food" .
:Fruit a owl:Class ; rdfs:subClassOf :Food ; rdfs:label "Fruit" .
:Organization a owl:Class ; rdfs:label "Organization" .
:Company a owl:Class ; rdfs:subClassOf :Organization ; rdfs:label "Company" .
"#;

/// Two documents, cognified in one run against [`ONTOLOGY`].
async fn cognified_with_ontology(first: &str, second: &str) -> (Harness, Uuid, Uuid) {
    use cognee_ontology::{OntologyFileInput, OntologyResolver, RdfLibOntologyResolver};
    let mut harness = Harness::new().await;
    let a = harness.add_file(first).await;
    let b = harness.add_file(second).await;
    let readers: Vec<Box<dyn std::io::Read>> =
        vec![Box::new(std::io::Cursor::new(ONTOLOGY.as_bytes().to_vec()))];
    let resolver =
        RdfLibOntologyResolver::new(OntologyFileInput::Readers(readers)).expect("ontology");
    assert!(resolver.is_loaded(), "the ontology loads");
    let items = vec![harness.data(a), harness.data(b)];
    harness
        .run_with_ontology(
            &extraction_config(),
            Arc::new(TypesLlm),
            items,
            Arc::new(resolver) as Arc<dyn OntologyResolver>,
        )
        .await
        .expect("cognify succeeds");
    (harness, a, b)
}

/// The graph's `is_a` edges as `(source name/type, target name/type)`.
async fn named_is_a_edges(harness: &Harness) -> BTreeSet<(String, String)> {
    let (nodes, edges) = harness.graph_db.get_graph_data().await.unwrap();
    let label = |id: &str| -> String {
        nodes
            .iter()
            .find(|(node, _)| node == id)
            .map(|(_, props)| {
                format!(
                    "{}/{}",
                    props.get("name").and_then(Value::as_str).unwrap_or("?"),
                    props.get("type").and_then(Value::as_str).unwrap_or("?")
                )
            })
            .unwrap_or_else(|| format!("missing {id}"))
    };
    edges
        .iter()
        .filter(|(_, _, relationship, _)| relationship == "is_a")
        .map(|(source, target, _, _)| (label(source), label(target)))
        .collect()
}

fn named(set: &[(&str, &str)]) -> BTreeSet<(String, String)> {
    set.iter()
        .map(|(source, target)| (source.to_string(), target.to_string()))
        .collect()
}

/// The graph id of the node named `name` with type `node_type`.
async fn node_named(harness: &Harness, name: &str, node_type: &str) -> Option<Uuid> {
    let (nodes, _) = harness.graph_db.get_graph_data().await.unwrap();
    nodes
        .into_iter()
        .find(|(_, props)| {
            props.get("name").and_then(Value::as_str) == Some(name)
                && props.get("type").and_then(Value::as_str) == Some(node_type)
        })
        .map(|(id, _)| Uuid::parse_str(&id).unwrap())
}

/// Shared by both documents: Apple, and the ontology root `class`. Only A
/// reaches `company` and its ancestor `organization`.
const SHARED_AND_A: [(&str, &str); 6] = [
    ("apple/Entity", "company/EntityType"),
    ("class/Entity", "class/EntityType"),
    ("company/EntityType", "class/EntityType"),
    ("company/EntityType", "organization/EntityType"),
    ("organization/Entity", "organization/EntityType"),
    ("organization/EntityType", "class/EntityType"),
];
/// Only B reaches `fruit` and its ancestor `food`.
const ONLY_B: [(&str, &str); 5] = [
    ("apple/Entity", "fruit/EntityType"),
    ("fruit/EntityType", "class/EntityType"),
    ("fruit/EntityType", "food/EntityType"),
    ("food/Entity", "food/EntityType"),
    ("food/EntityType", "class/EntityType"),
];

/// SDK-1694 O9: hard-deleting doc B keeps the ontology class *entities* doc A
/// still claims (`class`, `organization`), although their only edge is their
/// `is_a` and the hard delete's degree-one sweep reads the whole graph. Before
/// O9 the sweep checked the ledger for types only, so hard mode removed them;
/// soft mode, which runs no sweep, always kept them and still does. B's own
/// ontology class (`food`) goes in both modes with B, through the
/// data-scoped delete.
#[tokio::test]
async fn a_hard_delete_keeps_the_ontology_classes_another_document_claims() {
    for mode in [DeleteMode::Soft, DeleteMode::Hard] {
        let (harness, a, b) = cognified_with_ontology("Apple:Company", "Apple:Fruit").await;
        let mut before = named(&SHARED_AND_A);
        before.extend(named(&ONLY_B));
        assert_eq!(named_is_a_edges(&harness).await, before, "{mode:?}");
        let class = node_named(&harness, "class", "Entity").await.unwrap();
        let organization = node_named(&harness, "organization", "Entity")
            .await
            .unwrap();
        assert!(node_owners(&harness, organization).await.contains(&a));
        assert!(node_owners(&harness, class).await.contains(&a));
        for (id, name) in [(class, "class"), (organization, "organization")] {
            assert!(
                harness
                    .graph_db
                    .get_degree_one_nodes("Entity")
                    .await
                    .unwrap()
                    .iter()
                    .any(|(node, _)| node == &id.to_string()),
                "{name} is a degree-one Entity: the case the sweep must spare"
            );
        }

        delete(&harness, b, mode.clone()).await;

        assert_eq!(
            named_is_a_edges(&harness).await,
            named(&SHARED_AND_A),
            "{mode:?}: B's types and ontology ancestors go; A's classes and the shared root stay"
        );
        for (id, name) in [(class, "class"), (organization, "organization")] {
            assert!(has_node(&harness, id).await, "{mode:?}: {name} stays");
            assert!(
                has_point(&harness, "Entity", "name", id),
                "{mode:?}: {name}'s vector point stays"
            );
        }
        assert!(
            node_named(&harness, "food", "Entity").await.is_none(),
            "{mode:?}: B's class goes with B"
        );

        // A's delete takes its classes with it, hard or soft.
        delete(&harness, a, mode.clone()).await;
        let (nodes, edges) = harness.graph_db.get_graph_data().await.unwrap();
        assert!(nodes.is_empty(), "{mode:?}: {nodes:?}");
        assert!(edges.is_empty(), "{mode:?}: {edges:?}");
    }
}

/// Add an Entity named `name` to the graph with one `is_a` edge to the type
/// `company`, and, when `claim` names one, a ledger row for it with that
/// `data_id`.
async fn add_stray_entity(harness: &Harness, name: &str, claim: Option<Uuid>) -> Uuid {
    let id = Entity::id_for(name);
    harness
        .graph_db
        .add_node_raw(json!({"id": id.to_string(), "type": "Entity", "name": name}))
        .await
        .unwrap();
    harness
        .graph_db
        .add_edge(
            &id.to_string(),
            &type_id("company").to_string(),
            "is_a",
            None,
        )
        .await
        .unwrap();
    if let Some(data_id) = claim {
        upsert_nodes(
            &harness.db,
            &[GraphNode {
                id: Uuid::new_v4(),
                slug: id,
                user_id: harness.owner_id,
                data_id,
                dataset_id: harness.dataset_id,
                pipeline_run_id: None,
                label: Some(name.to_string()),
                node_type: "Entity".into(),
                indexed_fields: json!(["name"]),
                attributes: None,
                created_at: chrono::Utc::now(),
            }],
        )
        .await
        .unwrap();
    }
    id
}

/// What the sweep still removes after O9: a degree-one Entity no ledger row
/// names. One only a legacy nil-`data_id` row names is a claim, as it is in
/// the data-scoped delete, and stays. Soft mode removes neither.
#[tokio::test]
async fn the_hard_sweep_removes_only_the_nodes_no_ledger_row_names() {
    for mode in [DeleteMode::Soft, DeleteMode::Hard] {
        let (harness, a, b) = cognified("Apple:Company", "Pear:Fruit").await;
        let stray = add_stray_entity(&harness, "Stray", None).await;
        let legacy = add_stray_entity(&harness, "Legacy", Some(Uuid::nil())).await;

        delete(&harness, b, mode.clone()).await;

        let hard = matches!(mode, DeleteMode::Hard);
        assert_eq!(
            has_node(&harness, stray).await,
            !hard,
            "{mode:?}: an entity no row names is an orphan"
        );
        assert!(
            has_node(&harness, legacy).await,
            "{mode:?}: a nil row is a claim"
        );
        assert!(has_node(&harness, Entity::id_for("Apple")).await);
        assert!(has_node(&harness, type_id("company")).await);
        assert_eq!(
            node_owners(&harness, legacy).await,
            BTreeSet::from([Uuid::nil()])
        );
        assert!(
            node_owners(&harness, Entity::id_for("Apple"))
                .await
                .contains(&a)
        );
    }
}

// ── SDK-1046: the ontology-edge marker lives in the ledger only ─────────────

/// The property set Python's `add_data_points` leaves on every edge it
/// writes: `_create_edge_properties` (`source_node_id`, `target_node_id`,
/// `relationship_name`, `updated_at`), `Edge.to_properties`
/// (`relationship_type`, `edge_text`) and `ensure_default_edge_properties`
/// (`edge_object_id`, `feedback_weight`).
const PYTHON_EDGE_KEYS: [&str; 8] = [
    "edge_object_id",
    "edge_text",
    "feedback_weight",
    "relationship_name",
    "relationship_type",
    "source_node_id",
    "target_node_id",
    "updated_at",
];

/// The stored properties of the graph edge `source -relationship-> target`.
async fn graph_edge_properties(
    harness: &Harness,
    source: Uuid,
    relationship: &str,
    target: Uuid,
) -> Option<serde_json::Map<String, Value>> {
    let (_, edges) = harness.graph_db.get_graph_data().await.unwrap();
    edges
        .into_iter()
        .find(|(s, t, r, _)| {
            s == &source.to_string() && t == &target.to_string() && r == relationship
        })
        .map(|(_, _, _, properties)| {
            properties
                .into_iter()
                .map(|(key, value)| (key.into_owned(), value))
                .collect()
        })
}

/// The ledger rows of the edge `source -relationship-> target`.
async fn edge_rows(
    harness: &Harness,
    source: Uuid,
    relationship: &str,
    target: Uuid,
) -> Vec<GraphEdge> {
    harness
        .ledger_edges()
        .await
        .into_iter()
        .filter(|row| {
            row.source_node_id == source
                && row.destination_node_id == target
                && row.relationship_name == relationship
        })
        .collect()
}

/// SDK-1046: an ontology edge's graph copy carries Python's eight edge keys
/// and no `ontology_valid`, as an extracted edge's does; only its ledger row
/// says `ontology_valid: "true"`. That marker is what the delete reads
/// (`is_ontology_edge_row`, SDK-1565 S4), so deleting the document whose
/// lookup produced the edge still keeps it while another document claims both
/// endpoints. With the marker stripped from the row, the same delete takes
/// the edge: the ledger marker, not the graph, is what keeps it.
#[tokio::test]
async fn an_ontology_edge_is_marked_in_the_ledger_only_and_delete_keeps_it() {
    use cognee_ontology::{OntologyFileInput, OntologyResolver, RdfLibOntologyResolver};

    for keep_marker in [true, false] {
        let mut harness = Harness::new().await;
        let a = harness
            .add_file("Apple:Fruit Tree:Plant Apple~grows_on~Tree")
            .await;
        let b = harness.add_file("Banana:Fruit Bread:Food").await;
        let readers: Vec<Box<dyn std::io::Read>> =
            vec![Box::new(std::io::Cursor::new(ONTOLOGY.as_bytes().to_vec()))];
        let resolver =
            RdfLibOntologyResolver::new(OntologyFileInput::Readers(readers)).expect("ontology");
        harness
            .run_with_ontology(
                &extraction_config(),
                Arc::new(TypesLlm),
                vec![harness.data(a)],
                Arc::new(resolver) as Arc<dyn OntologyResolver>,
            )
            .await
            .expect("A's run, with the ontology, succeeds");
        // B declares both endpoint types, without an ontology, so it claims
        // them but not the edge between them.
        harness
            .run_over(&extraction_config(), &[b], Arc::new(TypesLlm))
            .await
            .expect("B's run succeeds");

        let (fruit, food) = (type_id("fruit"), type_id("food"));
        let ontology = graph_edge_properties(&harness, fruit, "is_a", food)
            .await
            .expect("A's ontology lookup wrote fruit -is_a-> food");
        let (apple, tree) = (Entity::id_for("Apple"), Entity::id_for("Tree"));
        let extracted = graph_edge_properties(&harness, apple, "grows_on", tree)
            .await
            .expect("A extracted apple -grows_on-> tree");
        for (kind, properties) in [("ontology", &ontology), ("extracted", &extracted)] {
            let keys: BTreeSet<&str> = properties.keys().map(String::as_str).collect();
            assert_eq!(
                keys,
                BTreeSet::from(PYTHON_EDGE_KEYS),
                "{kind} edge: {properties:?}"
            );
            assert_eq!(properties["feedback_weight"], json!(0.5), "{kind}");
        }
        assert_eq!(ontology["relationship_type"], json!("is_a"));
        assert_eq!(
            ontology["edge_object_id"],
            json!(
                cognee_utils::id_generation::generate_edge_object_id(
                    &fruit.to_string(),
                    &food.to_string(),
                    "is_a"
                )
                .to_string()
            )
        );

        let ontology_rows = edge_rows(&harness, fruit, "is_a", food).await;
        assert_eq!(
            ontology_rows
                .iter()
                .map(|row| row.data_id)
                .collect::<Vec<_>>(),
            vec![a],
            "only A's lookup produced the edge"
        );
        let attributes = ontology_rows[0].attributes.clone().expect("attributes");
        assert_eq!(attributes["ontology_valid"], json!("true"));
        assert_eq!(attributes["edge_object_id"], ontology["edge_object_id"]);
        for row in edge_rows(&harness, apple, "grows_on", tree).await {
            let attributes = row.attributes.expect("attributes");
            assert!(
                attributes.get("ontology_valid").is_none(),
                "an extracted edge's row carries no marker: {attributes}"
            );
        }

        if !keep_marker {
            let mut stripped = ontology_rows[0].clone();
            stripped
                .attributes
                .as_mut()
                .and_then(Value::as_object_mut)
                .expect("an object")
                .remove("ontology_valid");
            upsert_edges(&harness.db, &[stripped]).await.unwrap();
        }

        delete(&harness, a, DeleteMode::Soft).await;

        assert!(has_node(&harness, fruit).await && has_node(&harness, food).await);
        assert_eq!(
            graph_edge_properties(&harness, fruit, "is_a", food)
                .await
                .is_some(),
            keep_marker,
            "keep_marker {keep_marker}: the ledger marker decides whether the \
             ontology edge outlives A"
        );
    }
}
