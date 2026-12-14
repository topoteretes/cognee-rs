#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code — panics are acceptable failures"
)]
//! SDK-1565: the original two-dataset scenario, through the real cognify path
//! and the real delete service, on one shared store.
//!
//! Dataset A's document says Alice works at Acme. Dataset B's document names
//! Alice and Acme too, but not that relation. The entities are shared (their
//! ids come from their names), so deleting A — the dataset, or just its
//! document — keeps both, and before SDK-1694 O6 the `works_at` edge stayed
//! with them. Python's graph-provenance delete removes an edge with its last
//! source ref (`provenance_delete_planner.py` → `delete_edge_triples`); Rust
//! removes it with its last per-document ledger row (`delete_unowned_edges`).
//!
//! Each case runs on the mock graph store and on Ladybug, so the real adapter's
//! `delete_edge_triples` is exercised too, in soft and hard mode, and checks
//! that the preview predicted the graph edges the delete reports (SDK-1565 S1).
//!
//! SDK-1566 adds the hard-mode orphan sweep in the same shared store: it
//! keeps a degree-one type another dataset's ledger row still names, and
//! removes only a degree-one node no row names.
//!
//! Cognify no longer writes `EdgeType` points (SDK-2041, Python SDK-1613), but
//! the delete still frees the ones a store an earlier release wrote holds, so
//! every cognify here is followed by seeding them: one per graph edge's
//! retrieval text, as that release wrote them.
//!
//! Offline: a scripted LLM, mock embeddings, mock vectors, in-memory SQLite.

use crate::token_graph_llm;

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

use cognee_cognify::{CognifyConfig, cognify};
use cognee_database::ops::data::create_data;
use cognee_database::ops::datasets::{attach_data_to_dataset, create_dataset};
use cognee_database::ops::graph_storage::{get_edges_by_dataset, get_nodes_by_dataset};
use cognee_database::{
    DatabaseConnection, DeleteDb, PipelineRunRepository, SeaOrmPipelineRunRepository, connect,
    initialize,
};
use cognee_delete::{DeleteMode, DeleteRequest, DeleteScope, DeleteService};
use cognee_embedding::MockEmbeddingEngine;
use cognee_graph::{GraphDBTrait, LadybugAdapter};
use cognee_models::{Data, Dataset, EdgeType, Entity, EntityType};
use cognee_ontology::NoOpOntologyResolver;
use cognee_storage::{MockStorage, StorageTrait};
use cognee_test_utils::{MockGraphDB, MockVectorDB};
use cognee_vector::{VectorDB, VectorPoint};
use serde_json::json;
use tempfile::TempDir;
use token_graph_llm::TypesLlm;
use uuid::Uuid;

/// Dataset A's document: Alice works at Acme.
const A_TEXT: &str = "Alice:Person Acme:Company Alice~works_at~Acme";
/// Dataset B's document: the same two entities, no relation between them.
const B_TEXT: &str = "Alice:Person Acme:Company";
/// Dataset B's document when it says the same thing as A.
const B_CLAIMING_TEXT: &str = "Alice:Person Acme:Company Alice~works_at~Acme";

#[derive(Clone, Copy, Debug)]
enum Backend {
    Mock,
    Ladybug,
}

/// A graph edge by its triple.
type Triple = (String, String, String);

/// One store — database, file storage, graph, vectors — that two datasets
/// share, as in a single-user deployment.
struct Store {
    db: Arc<DatabaseConnection>,
    storage: Arc<dyn StorageTrait>,
    graph_db: Arc<dyn GraphDBTrait>,
    vector_db: Arc<MockVectorDB>,
    owner_id: Uuid,
    _dir: TempDir,
}

/// A dataset of one document.
struct Ds {
    id: Uuid,
    name: &'static str,
    data_id: Uuid,
}

impl Store {
    async fn new(backend: Backend) -> Self {
        let dir = TempDir::new().expect("temp dir");
        let conn = connect("sqlite::memory:").await.expect("connect sqlite");
        initialize(&conn).await.expect("initialize");
        let graph_db: Arc<dyn GraphDBTrait> = match backend {
            Backend::Mock => Arc::new(MockGraphDB::new()),
            Backend::Ladybug => {
                let path = dir.path().join("graph").to_string_lossy().to_string();
                Arc::new(LadybugAdapter::new(&path).await.expect("ladybug"))
            }
        };
        graph_db.initialize().await.expect("initialize the graph");
        Self {
            db: Arc::new(conn),
            storage: Arc::new(MockStorage::new()),
            graph_db,
            vector_db: Arc::new(MockVectorDB::new()),
            owner_id: Uuid::new_v4(),
            _dir: dir,
        }
    }

    /// Create the dataset `name` holding one document of `text`, and cognify it.
    async fn cognified_dataset(&self, name: &'static str, text: &str) -> Ds {
        let id = Uuid::new_v4();
        create_dataset(&self.db, Dataset::new(name.into(), self.owner_id, None, id))
            .await
            .expect("create the dataset");
        let data_id = Uuid::new_v4();
        let location = self
            .storage
            .store(text.as_bytes(), &format!("{name}-{data_id}"))
            .await
            .expect("store the file");
        let data = Data::builder(
            data_id,
            format!("{name}.txt"),
            location,
            format!("{name}.txt"),
            "txt",
            "text/plain",
            format!("hash-{data_id}"),
            self.owner_id,
        )
        .build();
        create_data(&self.db, data.clone())
            .await
            .expect("persist the Data row");
        attach_data_to_dataset(&self.db, id, data_id)
            .await
            .expect("attach to the dataset");

        let config = CognifyConfig::default()
            .with_chunk_size(1500)
            .with_max_parallel_extractions(1)
            .with_summarization(false);
        let repo: Arc<dyn PipelineRunRepository> =
            Arc::new(SeaOrmPipelineRunRepository::new(Arc::clone(&self.db)));
        let pool: Arc<dyn cognee_core::CpuPool> = Arc::new(
            cognee_core::RayonThreadPool::with_default_threads().expect("RayonThreadPool"),
        );
        cognify(
            vec![data],
            id,
            Some(self.owner_id),
            None,
            None,
            Arc::new(TypesLlm),
            Arc::clone(&self.storage),
            Arc::clone(&self.graph_db),
            Arc::clone(&self.vector_db) as Arc<dyn VectorDB>,
            Arc::new(MockEmbeddingEngine::new(8)),
            self.db.clone(),
            repo,
            pool,
            Arc::new(NoOpOntologyResolver::new()),
            &config,
        )
        .await
        .expect("cognify succeeds");
        assert!(
            !self
                .vector_db
                .has_collection("EdgeType", "relationship_name")
                .await
                .expect("collection lookup"),
            "edges are not embedded, and the run drops a legacy collection"
        );
        self.seed_legacy_edge_type_points().await;
        Ds { id, name, data_id }
    }

    /// One `EdgeType_relationship_name` point per retrieval text of the
    /// graph's edges, as a release before SDK-2041 wrote them.
    async fn seed_legacy_edge_type_points(&self) {
        let (_, edges) = self.graph_db.get_graph_data().await.expect("read graph");
        let points: HashMap<Uuid, VectorPoint> = edges
            .into_iter()
            .filter_map(|(_, _, relationship, properties)| {
                let text = EdgeType::retrieval_text(
                    properties.get("edge_text").and_then(|v| v.as_str()),
                    &relationship,
                );
                let id = EdgeType::point_id_for(Some(&text), &relationship)?;
                Some((
                    id,
                    VectorPoint {
                        id,
                        vector: vec![0.5; 8],
                        metadata: HashMap::from([
                            ("id".to_string(), json!(id.to_string())),
                            ("text".to_string(), json!(text)),
                        ]),
                    },
                ))
            })
            .collect();
        self.vector_db
            .create_collection("EdgeType", "relationship_name", 8)
            .await
            .expect("create the legacy collection");
        let points: Vec<VectorPoint> = points.into_values().collect();
        self.vector_db
            .index_points("EdgeType", "relationship_name", &points)
            .await
            .expect("seed the legacy points");
    }

    /// Preview and execute `scope`, check the preview predicted the graph
    /// edges (and, for a dataset, the vector points) the delete reports and
    /// that the edge report (with the edges of the nodes the hard-mode sweep
    /// removes) is what left the graph, and return that count.
    async fn delete(&self, scope: DeleteScope, mode: DeleteMode) -> usize {
        let service = DeleteService::new(
            Arc::clone(&self.storage),
            self.db.clone() as Arc<dyn DeleteDb>,
        )
        .with_graph_db(Arc::clone(&self.graph_db))
        .with_vector_db(Arc::clone(&self.vector_db) as Arc<dyn VectorDB>);
        let request = DeleteRequest {
            scope,
            mode,
            memory_only: false,
        };
        let before = self.edges().await.len();
        let preview = service.preview(&request).await.expect("preview succeeds");
        let result = service.execute(&request).await.expect("delete succeeds");
        assert_eq!(
            preview.graph_edges_to_delete, result.deleted_graph_edges,
            "the preview predicts the graph edges the delete removes"
        );
        // A data-item preview does not count vector points yet (SDK-1383).
        if matches!(request.scope, DeleteScope::Dataset { .. }) {
            assert_eq!(
                preview.vector_points_to_delete, result.deleted_vector_points,
                "the preview predicts the vector points the delete removes, \
                 the EdgeType points of the edges that leave included"
            );
        }
        // The hard-mode sweep does not report the edge each degree-one node
        // it removes takes with it (`DeleteResult::deleted_graph_edges`);
        // no two swept nodes here share that edge.
        let swept = result.deleted_orphan_entities + result.deleted_orphan_entity_types;
        assert_eq!(
            before - self.edges().await.len(),
            result.deleted_graph_edges + swept,
            "the reported count, and the swept nodes' edges, is what left the graph"
        );
        result.deleted_graph_edges
    }

    async fn edges(&self) -> BTreeSet<Triple> {
        let (_, edges) = self.graph_db.get_graph_data().await.expect("read graph");
        edges
            .into_iter()
            .map(|(source, target, relationship, _)| (source, target, relationship))
            .collect()
    }

    async fn has_node(&self, id: Uuid) -> bool {
        self.graph_db
            .has_node(&id.to_string())
            .await
            .expect("has_node")
    }

    /// The `EdgeType` point id the graph edge `alice -works_at-> acme`
    /// indexes under, from the `edge_text` cognify stamped on it.
    async fn works_at_point(&self) -> Uuid {
        let (_, edges) = self.graph_db.get_graph_data().await.expect("read graph");
        let (_, _, relationship, properties) = edges
            .into_iter()
            .find(|(source, target, relationship, _)| {
                (source.as_str(), target.as_str(), relationship.as_str())
                    == (alice().as_str(), acme().as_str(), "works_at")
            })
            .expect("the works_at edge is in the graph");
        let edge_text = properties.get("edge_text").and_then(|v| v.as_str());
        EdgeType::point_id_for(edge_text, &relationship).expect("a retrieval text")
    }

    fn has_edge_type_point(&self, id: Uuid) -> bool {
        self.vector_db
            .get_payload("EdgeType", "relationship_name", id)
            .is_some()
    }

    /// The graph edges dataset `ds`'s ledger rows name, as the graph keys them.
    async fn ledger_triples(&self, ds: &Ds) -> BTreeSet<Triple> {
        get_edges_by_dataset(&self.db, ds.id)
            .await
            .expect("read the edge ledger")
            .into_iter()
            .map(|row| {
                (
                    row.source_node_id.to_string(),
                    row.destination_node_id.to_string(),
                    // A row keys a `contains` or semantic edge on its text and
                    // keeps the graph's relationship name as the label.
                    row.label.unwrap_or(row.relationship_name),
                )
            })
            .collect()
    }

    /// Dataset `ds`'s ledger rows, nodes and edges, as comparable strings.
    async fn ledger(&self, ds: &Ds) -> (BTreeSet<String>, BTreeSet<String>) {
        let nodes = get_nodes_by_dataset(&self.db, ds.id)
            .await
            .expect("read the node ledger")
            .into_iter()
            .map(|row| format!("{} {}", row.slug, row.data_id))
            .collect();
        let edges = get_edges_by_dataset(&self.db, ds.id)
            .await
            .expect("read the edge ledger")
            .into_iter()
            .map(|row| {
                format!(
                    "{} {} {} {}",
                    row.source_node_id, row.relationship_name, row.destination_node_id, row.data_id
                )
            })
            .collect();
        (nodes, edges)
    }
}

fn alice() -> String {
    Entity::id_for("Alice").to_string()
}

fn acme() -> String {
    Entity::id_for("Acme").to_string()
}

fn works_at() -> Triple {
    (alice(), acme(), "works_at".to_string())
}

/// How dataset A goes: the whole dataset, or only its document.
#[derive(Clone, Copy, Debug)]
enum Target {
    Dataset,
    Document,
}

fn scope(store: &Store, a: &Ds, target: Target) -> DeleteScope {
    match target {
        Target::Dataset => DeleteScope::Dataset {
            owner_id: store.owner_id,
            dataset_name: a.name.to_string(),
            tenant_id: None,
        },
        Target::Document => DeleteScope::DataInDataset {
            dataset_id: a.id,
            data_id: a.data_id,
            delete_dataset_if_empty: false,
        },
    }
}

/// The ticket's scenario: deleting A (the dataset, or its document) removes
/// the `works_at` edge only A produced and its `EdgeType` point, though Alice
/// and Acme stay for B; B's edges and ledger rows are untouched.
#[tokio::test]
async fn deleting_a_dataset_removes_the_edge_only_it_produced_between_shared_entities() {
    for backend in [Backend::Mock, Backend::Ladybug] {
        for target in [Target::Dataset, Target::Document] {
            for mode in [DeleteMode::Soft, DeleteMode::Hard] {
                let case = format!("{backend:?}/{target:?}/{mode:?}");
                let store = Store::new(backend).await;
                let a = store.cognified_dataset("dataset_a", A_TEXT).await;
                let b = store.cognified_dataset("dataset_b", B_TEXT).await;

                assert!(store.edges().await.contains(&works_at()), "{case}");
                assert!(store.ledger_triples(&a).await.contains(&works_at()));
                let b_edges = store.ledger_triples(&b).await;
                assert!(!b_edges.is_empty(), "{case}: B has edges of its own");
                assert!(
                    !b_edges.contains(&works_at()),
                    "{case}: B does not say Alice works at Acme"
                );
                let b_ledger = store.ledger(&b).await;
                let point = store.works_at_point().await;
                assert!(store.has_edge_type_point(point), "{case}");

                let removed = store.delete(scope(&store, &a, target), mode.clone()).await;

                assert!(removed > 0, "{case}: works_at at least is reported");
                let edges = store.edges().await;
                assert!(
                    !edges.contains(&works_at()),
                    "{case}: the edge only A produced goes, though both endpoints stay"
                );
                let (alice, acme) = (Entity::id_for("Alice"), Entity::id_for("Acme"));
                assert!(
                    store.has_node(alice).await && store.has_node(acme).await,
                    "{case}: B still names Alice and Acme"
                );
                assert!(
                    b_edges.is_subset(&edges),
                    "{case}: every edge of B stays: missing {:?}",
                    b_edges.difference(&edges).collect::<Vec<_>>()
                );
                assert_eq!(store.ledger(&b).await, b_ledger, "{case}: B's rows stay");
                assert!(
                    !store.has_edge_type_point(point),
                    "{case}: the edge's EdgeType point goes with it"
                );
                assert!(
                    !store.ledger_triples(&a).await.contains(&works_at()),
                    "{case}: and so do A's rows for it"
                );
            }
        }
    }
}

/// The same delete when B says Alice works at Acme too: B's row still claims
/// the edge, so it and its `EdgeType` point stay.
///
/// B found the edge already in the graph, so its row records no default
/// `edge_text` (only new edges are stamped) and names the bare `works_at`
/// text rather than A's "alice works at acme.". The dataset delete used to
/// weigh the texts of all of A's rows, the edge's included, and dropped that
/// point while the edge stayed; it now weighs only the edges that leave the
/// graph, as the data delete and the run sweep do.
#[tokio::test]
async fn an_edge_another_dataset_still_produces_stays() {
    for backend in [Backend::Mock, Backend::Ladybug] {
        for target in [Target::Dataset, Target::Document] {
            let case = format!("{backend:?}/{target:?}");
            let store = Store::new(backend).await;
            let a = store.cognified_dataset("dataset_a", A_TEXT).await;
            let b = store.cognified_dataset("dataset_b", B_CLAIMING_TEXT).await;
            assert!(store.ledger_triples(&b).await.contains(&works_at()));
            let b_edges = store.ledger_triples(&b).await;
            let b_ledger = store.ledger(&b).await;
            let point = store.works_at_point().await;

            store
                .delete(scope(&store, &a, target), DeleteMode::Soft)
                .await;

            let edges = store.edges().await;
            assert!(edges.contains(&works_at()), "{case}: B still claims it");
            assert!(b_edges.is_subset(&edges), "{case}");
            assert_eq!(store.ledger(&b).await, b_ledger, "{case}");
            assert!(store.has_edge_type_point(point), "{case}: its point stays");
        }
    }
}

/// Then B goes too (SDK-1565 review): B's row was the edge's last, so the
/// edge leaves the graph and its `EdgeType` point with it. B's row records
/// the bare `works_at` text while the point is keyed on the graph edge's
/// "alice works at acme.", so the delete reads the text of an edge that
/// leaves from the graph, as Python's `_cleanup_orphaned_edge_types` takes it
/// from the edge itself, rather than from the row alone.
#[tokio::test]
async fn the_last_dataset_to_produce_an_edge_frees_its_point() {
    for backend in [Backend::Mock, Backend::Ladybug] {
        for target in [Target::Dataset, Target::Document] {
            for mode in [DeleteMode::Soft, DeleteMode::Hard] {
                let case = format!("{backend:?}/{target:?}/{mode:?}");
                let store = Store::new(backend).await;
                let a = store.cognified_dataset("dataset_a", A_TEXT).await;
                let b = store.cognified_dataset("dataset_b", B_CLAIMING_TEXT).await;
                let point = store.works_at_point().await;

                store.delete(scope(&store, &a, target), mode.clone()).await;
                assert!(store.has_edge_type_point(point), "{case}: B keeps it");

                let removed = store.delete(scope(&store, &b, target), mode.clone()).await;

                assert!(removed > 0, "{case}");
                assert!(
                    !store.edges().await.contains(&works_at()),
                    "{case}: the edge goes with its last producer"
                );
                assert!(
                    !store.has_edge_type_point(point),
                    "{case}: and so does its EdgeType point"
                );
            }
        }
    }
}

/// SDK-1566: dataset A's document says Paris is a city.
const PARIS_TEXT: &str = "Paris:City";
/// SDK-1566: dataset B's document says Rome is a city.
const ROME_TEXT: &str = "Rome:City";

fn city() -> Uuid {
    EntityType::id_for("city")
}

impl Store {
    fn has_point(&self, data_type: &str, id: Uuid) -> bool {
        self.vector_db.get_payload(data_type, "name", id).is_some()
    }

    /// The graph's `is_a` edges, as `(entity, type)` ids.
    async fn is_a_edges(&self) -> BTreeSet<(String, String)> {
        self.edges()
            .await
            .into_iter()
            .filter(|(_, _, relationship)| relationship == "is_a")
            .map(|(source, target, _)| (source, target))
            .collect()
    }

    /// The node slugs dataset `ds`'s ledger rows name.
    async fn ledger_slugs(&self, ds: &Ds) -> BTreeSet<Uuid> {
        get_nodes_by_dataset(&self.db, ds.id)
            .await
            .expect("read the node ledger")
            .into_iter()
            .map(|row| row.slug)
            .collect()
    }

    /// The ids of the degree-one nodes of `node_type`, the sweep's candidates.
    async fn degree_one(&self, node_type: &str) -> BTreeSet<String> {
        self.graph_db
            .get_degree_one_nodes(node_type)
            .await
            .expect("read the degree-one nodes")
            .into_iter()
            .map(|(id, _)| id)
            .collect()
    }

    /// Every EntityType node in the graph has a ledger row in one of
    /// `datasets`: cognify writes the row before the node.
    async fn assert_every_type_is_ledgered(&self, datasets: &[&Ds], case: &str) {
        let mut slugs = BTreeSet::new();
        for ds in datasets {
            slugs.extend(self.ledger_slugs(ds).await);
        }
        let (nodes, _) = self.graph_db.get_graph_data().await.expect("read graph");
        let types: Vec<String> = nodes
            .into_iter()
            .filter(|(_, props)| props.get("type").and_then(|v| v.as_str()) == Some("EntityType"))
            .map(|(id, _)| id)
            .collect();
        assert!(!types.is_empty(), "{case}: cognify wrote a type");
        for id in types {
            let slug = Uuid::parse_str(&id).expect("a type id is a UUID");
            assert!(slugs.contains(&slug), "{case}: type {id} has no ledger row");
        }
    }

    /// Plant an Entity named `name` that no ledger row names: a graph node,
    /// one `is_a` edge to `city`, and its `Entity`/`name` vector point — what
    /// old data, a failed delete or a write from outside cognee leaves.
    async fn add_unledgered_entity(&self, name: &str) -> Uuid {
        let id = Entity::id_for(name);
        self.graph_db
            .add_node_raw(json!({"id": id.to_string(), "type": "Entity", "name": name}))
            .await
            .expect("add the stray node");
        self.graph_db
            .add_edge(&id.to_string(), &city().to_string(), "is_a", None)
            .await
            .expect("add the stray edge");
        let point = VectorPoint {
            id,
            vector: vec![0.5; 8],
            metadata: HashMap::from([("text".to_string(), json!(name))]),
        };
        self.vector_db
            .upsert_raw_vectors("Entity", "name", &[point])
            .await
            .expect("add the stray point");
        id
    }
}

/// SDK-1566, the ticket's scenario: A says Paris is a city and B says Rome
/// is a city, in one shared store. Deleting A leaves `city` with one edge,
/// Rome's `is_a`, so it is a candidate of the hard-mode degree-one sweep.
/// B's ledger row still names it, so the sweep keeps it with its vector
/// point (since cognee-rs #496). Python never sweeps here at all:
/// `datasets.delete_data` always passes `mode="soft"`.
#[tokio::test]
async fn a_hard_delete_keeps_the_type_another_datasets_entity_still_has() {
    for backend in [Backend::Mock, Backend::Ladybug] {
        for target in [Target::Dataset, Target::Document] {
            for mode in [DeleteMode::Soft, DeleteMode::Hard] {
                let case = format!("{backend:?}/{target:?}/{mode:?}");
                let store = Store::new(backend).await;
                let a = store.cognified_dataset("dataset_a", PARIS_TEXT).await;
                let b = store.cognified_dataset("dataset_b", ROME_TEXT).await;
                let (paris, rome) = (Entity::id_for("Paris"), Entity::id_for("Rome"));
                let is_a = |entity: Uuid| (entity.to_string(), city().to_string());

                store.assert_every_type_is_ledgered(&[&a, &b], &case).await;
                assert_eq!(
                    store.is_a_edges().await,
                    BTreeSet::from([is_a(paris), is_a(rome)]),
                    "{case}: city has two is_a edges"
                );
                assert!(store.ledger_slugs(&a).await.contains(&city()), "{case}");
                assert!(store.ledger_slugs(&b).await.contains(&city()), "{case}");
                assert!(store.has_point("EntityType", city()), "{case}");
                assert!(store.has_point("Entity", paris), "{case}");
                let b_ledger = store.ledger(&b).await;

                store.delete(scope(&store, &a, target), mode.clone()).await;

                assert!(store.has_node(city()).await, "{case}: B still claims city");
                assert!(
                    store
                        .degree_one("EntityType")
                        .await
                        .contains(&city().to_string()),
                    "{case}: city is a sweep candidate, the case under test"
                );
                assert!(
                    store.has_point("EntityType", city()),
                    "{case}: and its point"
                );
                assert!(store.has_node(rome).await, "{case}: Rome stays");
                assert!(store.has_point("Entity", rome), "{case}: with its point");
                assert_eq!(
                    store.is_a_edges().await,
                    BTreeSet::from([is_a(rome)]),
                    "{case}: only Rome's is_a edge is left"
                );
                assert!(!store.has_node(paris).await, "{case}: Paris goes with A");
                assert!(!store.has_point("Entity", paris), "{case}: and its point");
                assert_eq!(store.ledger(&b).await, b_ledger, "{case}: B's rows stay");
            }
        }
    }
}

/// SDK-1566: what the hard-mode sweep still removes in a shared store. A
/// degree-one Entity that no ledger row names goes with its vector point,
/// though it hangs off B's type and A never mentioned it. Soft mode keeps
/// it, as Python does on every path.
#[tokio::test]
async fn a_hard_delete_sweeps_an_unledgered_node_of_another_dataset_and_soft_keeps_it() {
    for backend in [Backend::Mock, Backend::Ladybug] {
        for target in [Target::Dataset, Target::Document] {
            for mode in [DeleteMode::Soft, DeleteMode::Hard] {
                let case = format!("{backend:?}/{target:?}/{mode:?}");
                let store = Store::new(backend).await;
                let a = store.cognified_dataset("dataset_a", PARIS_TEXT).await;
                let b = store.cognified_dataset("dataset_b", ROME_TEXT).await;
                let stray = store.add_unledgered_entity("Stray").await;
                assert!(store.has_node(stray).await, "{case}");
                assert!(store.has_point("Entity", stray), "{case}");
                assert!(!store.ledger_slugs(&a).await.contains(&stray), "{case}");
                assert!(!store.ledger_slugs(&b).await.contains(&stray), "{case}");

                store.delete(scope(&store, &a, target), mode.clone()).await;

                let kept = matches!(mode, DeleteMode::Soft);
                assert_eq!(
                    store.has_node(stray).await,
                    kept,
                    "{case}: hard sweeps the node no row names, soft keeps it"
                );
                assert_eq!(store.has_point("Entity", stray), kept, "{case}: its point");
                assert!(store.has_node(city()).await, "{case}: B's type stays");
                assert!(store.has_node(Entity::id_for("Rome")).await, "{case}");
            }
        }
    }
}
