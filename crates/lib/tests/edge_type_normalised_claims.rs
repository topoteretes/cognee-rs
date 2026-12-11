#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code — panics are acceptable failures"
)]
//! SDK-2001: two edges whose retrieval texts differ only by case share one
//! `EdgeType_relationship_name` point (the id hashes the normalised text).
//! Deleting either one keeps the point and deleting the last one removes it,
//! on the data delete, the dataset delete and the run sweep, with every store
//! (file SQLite ledger, Ladybug graph, LanceDB vectors) closed and reopened
//! between the deletes.
//!
//! The data and dataset deletes also run with no graph database. There the
//! graph's in-use check is skipped and the ledger's claim check alone decides,
//! so those cases fail if the ledger compares raw text rather than point ids.
//! With Ladybug present, the surviving edge in the graph also keeps the point.
#![cfg(all(feature = "ladybug", feature = "lancedb", feature = "sqlite"))]

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use cognee::database::{
    DatabaseConnection, DeleteDb, GraphEdge as LedgerEdge, GraphNode as LedgerNode, connect,
    initialize, ops,
};
use cognee::delete::{
    DeleteMode, DeleteRequest, DeleteScope, DeleteService, RunSweeper, SweepScope,
};
use cognee::graph::{GraphDBTrait, LadybugAdapter};
use cognee::models::{Data, Dataset, EdgeType};
use cognee::storage::StorageTrait;
use cognee_test_utils::MockStorage;
use cognee_vector::{LanceDbAdapter, VectorDB, VectorPoint};
use serde_json::json;
use uuid::Uuid;

const EDGE_TYPE: (&str, &str) = ("EdgeType", "relationship_name");
const FIRST_TEXT: &str = "alice uses sqlite.";
const SECOND_TEXT: &str = "Alice Uses SQLite.";

/// The three stores, opened from `dir`.
struct Stores {
    db: Arc<DatabaseConnection>,
    graph: Option<Arc<LadybugAdapter>>,
    vector: Arc<LanceDbAdapter>,
}

impl Stores {
    async fn open(dir: &Path, with_graph: bool) -> Self {
        let url = format!("sqlite://{}?mode=rwc", dir.join("ledger.db").display());
        let db = connect(&url).await.expect("connect");
        initialize(&db).await.expect("migrate");
        let graph = if with_graph {
            let path = dir.join("graph.db");
            let adapter = LadybugAdapter::new(path.to_str().unwrap())
                .await
                .expect("ladybug");
            adapter.initialize().await.expect("ladybug schema");
            Some(Arc::new(adapter))
        } else {
            None
        };
        let vector = LanceDbAdapter::new(dir.join("vectors"))
            .await
            .expect("lancedb");
        Self {
            db: Arc::new(db),
            graph,
            vector: Arc::new(vector),
        }
    }

    async fn close(self) {
        if let Some(graph) = &self.graph {
            GraphDBTrait::close(graph.as_ref())
                .await
                .expect("close graph");
        }
        self.db
            .as_ref()
            .clone()
            .close()
            .await
            .expect("close ledger");
    }

    fn graph(&self) -> Option<Arc<dyn GraphDBTrait>> {
        self.graph
            .clone()
            .map(|graph| graph as Arc<dyn GraphDBTrait>)
    }

    fn service(&self, storage: &Arc<MockStorage>) -> DeleteService {
        let mut service = DeleteService::new(
            storage.clone() as Arc<dyn StorageTrait>,
            self.db.clone() as Arc<dyn DeleteDb>,
        )
        .with_vector_db(self.vector.clone() as Arc<dyn VectorDB>);
        if let Some(graph) = self.graph() {
            service = service.with_graph_db(graph);
        }
        service
    }

    async fn point_exists(&self, point: Uuid) -> bool {
        !self
            .vector
            .retrieve(EDGE_TYPE.0, EDGE_TYPE.1, &[point])
            .await
            .expect("retrieve")
            .is_empty()
    }
}

/// One data item whose one edge (between two nodes only it names) carries
/// `edge_text`, written to the ledger and, when there is one, the graph.
struct Item {
    dataset_id: Uuid,
    dataset_name: String,
    data_id: Uuid,
    run_id: Uuid,
}

async fn seed_item(
    stores: &Stores,
    storage: &MockStorage,
    owner: Uuid,
    dataset: (Uuid, &str),
    edge_text: &str,
) -> Item {
    let (dataset_id, dataset_name) = dataset;
    let db = stores.db.as_ref();
    if ops::datasets::get_dataset(db, dataset_id)
        .await
        .expect("get dataset")
        .is_none()
    {
        let record = Dataset::new(dataset_name.to_string(), owner, None, dataset_id);
        ops::datasets::create_dataset(db, record)
            .await
            .expect("dataset");
    }
    let data_id = Uuid::new_v4();
    let name = format!("{data_id}.txt");
    let location = storage.store(edge_text.as_bytes(), &name).await.unwrap();
    let data = Data::builder(
        data_id,
        &name,
        &location,
        format!("file://{name}"),
        "txt",
        "text/plain",
        format!("hash-{data_id}"),
        owner,
    )
    .build();
    ops::data::create_data(db, data).await.expect("data");
    ops::datasets::attach_data_to_dataset(db, dataset_id, data_id)
        .await
        .expect("attach");

    let run_id = Uuid::new_v4();
    let (source, target) = (Uuid::new_v4(), Uuid::new_v4());
    let nodes: Vec<LedgerNode> = [source, target]
        .into_iter()
        .map(|slug| LedgerNode {
            id: Uuid::new_v4(),
            slug,
            user_id: owner,
            data_id,
            dataset_id,
            pipeline_run_id: Some(run_id),
            label: Some(format!("n-{slug}")),
            node_type: "Entity".into(),
            indexed_fields: json!([]),
            attributes: None,
            created_at: chrono::Utc::now(),
        })
        .collect();
    ops::graph_storage::upsert_nodes(db, &nodes)
        .await
        .expect("node rows");
    let edge = LedgerEdge {
        id: Uuid::new_v4(),
        slug: Uuid::new_v4(),
        user_id: owner,
        data_id,
        dataset_id,
        pipeline_run_id: Some(run_id),
        source_node_id: source,
        destination_node_id: target,
        relationship_name: "uses".into(),
        label: None,
        attributes: Some(json!({ "edge_text": edge_text })),
        created_at: chrono::Utc::now(),
    };
    ops::graph_storage::upsert_edges(db, std::slice::from_ref(&edge))
        .await
        .expect("edge row");

    if let Some(graph) = stores.graph() {
        for id in [source, target] {
            graph
                .add_node_raw(
                    json!({ "id": id.to_string(), "type": "Entity", "name": format!("n-{id}") }),
                )
                .await
                .expect("graph node");
        }
        graph
            .add_edge(
                &source.to_string(),
                &target.to_string(),
                "uses",
                Some(HashMap::from([(
                    std::borrow::Cow::Borrowed("edge_text"),
                    json!(edge_text),
                )])),
            )
            .await
            .expect("graph edge");
    }

    Item {
        dataset_id,
        dataset_name: dataset_name.to_string(),
        data_id,
        run_id,
    }
}

/// Index the one `EdgeType` point both texts map to.
async fn seed_point(stores: &Stores) -> Uuid {
    let point = EdgeType::point_id_for(Some(FIRST_TEXT), "").expect("non-blank");
    assert_eq!(
        EdgeType::point_id_for(Some(SECOND_TEXT), ""),
        Some(point),
        "the case only tests anything if both texts share one point"
    );
    if !stores
        .vector
        .has_collection(EDGE_TYPE.0, EDGE_TYPE.1)
        .await
        .expect("has_collection")
    {
        stores
            .vector
            .create_collection(EDGE_TYPE.0, EDGE_TYPE.1, 3)
            .await
            .expect("collection");
    }
    stores
        .vector
        .index_points(
            EDGE_TYPE.0,
            EDGE_TYPE.1,
            &[VectorPoint::new(point, vec![1.0, 0.0, 0.0])],
        )
        .await
        .expect("index");
    point
}

#[derive(Clone, Copy, Debug)]
enum DeletePath {
    Data,
    Dataset,
    RunSweep,
}

async fn delete(
    stores: &Stores,
    storage: &Arc<MockStorage>,
    owner: Uuid,
    item: &Item,
    path: DeletePath,
) {
    match path {
        DeletePath::Data => {
            let request = DeleteRequest {
                scope: DeleteScope::DataInDataset {
                    dataset_id: item.dataset_id,
                    data_id: item.data_id,
                    delete_dataset_if_empty: false,
                },
                mode: DeleteMode::Soft,
                memory_only: false,
            };
            stores
                .service(storage)
                .execute(&request)
                .await
                .expect("data delete");
        }
        DeletePath::Dataset => {
            let request = DeleteRequest {
                scope: DeleteScope::Dataset {
                    owner_id: owner,
                    dataset_name: item.dataset_name.clone(),
                    tenant_id: None,
                },
                mode: DeleteMode::Soft,
                memory_only: false,
            };
            stores
                .service(storage)
                .execute(&request)
                .await
                .expect("dataset delete");
        }
        DeletePath::RunSweep => {
            let sweeper = RunSweeper::new(
                stores.db.clone(),
                stores.graph().expect("the run sweep needs a graph"),
                stores.vector.clone() as Arc<dyn VectorDB>,
            );
            sweeper
                .sweep(&SweepScope::for_data(
                    item.run_id,
                    item.dataset_id,
                    vec![item.data_id],
                ))
                .await
                .expect("run sweep");
        }
    }
}

async fn case(path: DeletePath, with_graph: bool) {
    let dir = tempfile::tempdir().expect("tempdir");
    let storage = Arc::new(MockStorage::new());
    let owner = Uuid::new_v4();
    let shared = (Uuid::new_v4(), "shared");
    let (first_dataset, second_dataset) = match path {
        DeletePath::Dataset => ((Uuid::new_v4(), "first"), (Uuid::new_v4(), "second")),
        DeletePath::Data | DeletePath::RunSweep => (shared, shared),
    };

    let stores = Stores::open(dir.path(), with_graph).await;
    let first = seed_item(&stores, &storage, owner, first_dataset, FIRST_TEXT).await;
    let second = seed_item(&stores, &storage, owner, second_dataset, SECOND_TEXT).await;
    let point = seed_point(&stores).await;
    stores.close().await;

    let stores = Stores::open(dir.path(), with_graph).await;
    delete(&stores, &storage, owner, &first, path).await;
    stores.close().await;

    let stores = Stores::open(dir.path(), with_graph).await;
    assert!(
        stores.point_exists(point).await,
        "{path:?} (graph: {with_graph}): {SECOND_TEXT:?} still claims the point {FIRST_TEXT:?} shares"
    );
    delete(&stores, &storage, owner, &second, path).await;
    stores.close().await;

    let stores = Stores::open(dir.path(), with_graph).await;
    assert!(
        !stores.point_exists(point).await,
        "{path:?} (graph: {with_graph}): the last claimant is gone, so is the point"
    );
    stores.close().await;
}

#[tokio::test]
async fn data_delete_keeps_a_point_a_case_variant_claims_without_a_graph() {
    case(DeletePath::Data, false).await;
}

#[tokio::test]
async fn dataset_delete_keeps_a_point_a_case_variant_claims_without_a_graph() {
    case(DeletePath::Dataset, false).await;
}

#[tokio::test]
async fn data_delete_keeps_a_point_a_case_variant_claims_on_ladybug() {
    case(DeletePath::Data, true).await;
}

#[tokio::test]
async fn dataset_delete_keeps_a_point_a_case_variant_claims_on_ladybug() {
    case(DeletePath::Dataset, true).await;
}

#[tokio::test]
async fn run_sweep_keeps_a_point_a_case_variant_claims_on_ladybug() {
    case(DeletePath::RunSweep, true).await;
}
