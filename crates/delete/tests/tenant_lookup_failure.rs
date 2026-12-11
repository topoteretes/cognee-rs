#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code — panics are acceptable failures"
)]
//! SDK-1565 S4: a delete reads the ledger tenants of its datasets after it
//! has selected its rows and before it removes anything. When that read
//! fails, the delete fails instead of narrowing the tenants it tries (which
//! would leave a tenant dataset's per-document edges behind silently), and
//! the graph and the ledger are as they were, so the delete can be retried.

use std::sync::Arc;

use cognee_database::ops::graph_storage::{get_edges_by_dataset, upsert_edges, upsert_nodes};
use cognee_database::{
    DatabaseConnection, DeleteDb, GraphEdge, GraphNode, connect, initialize, ops,
};
use cognee_delete::{DeleteMode, DeleteRequest, DeleteScope, DeleteService};
use cognee_graph::{GraphDBTrait, MockGraphDB};
use cognee_models::{Data, Dataset};
use cognee_storage::{MockStorage, StorageTrait};
use cognee_test_utils::FailingDeleteDb;
use uuid::Uuid;

struct Fixture {
    db: Arc<DatabaseConnection>,
    graph: Arc<MockGraphDB>,
    storage: Arc<MockStorage>,
    dataset: Uuid,
    data: Uuid,
}

impl Fixture {
    /// One dataset, one item, and the item's per-document edge between two
    /// entities another dataset also names: the delete would remove it
    /// directly once it knew the dataset's tenant.
    async fn new() -> Self {
        let db = connect("sqlite::memory:").await.unwrap();
        initialize(&db).await.unwrap();
        let db = Arc::new(db);
        let storage = Arc::new(MockStorage::new());
        let graph = Arc::new(MockGraphDB::new());
        let owner = Uuid::new_v4();
        let (dataset, data) = Self::item(&db, &storage, owner, "ds").await;
        let (other, other_data) = Self::item(&db, &storage, owner, "other").await;
        let (alice, acme) = (Uuid::new_v4(), Uuid::new_v4());
        let node = |dataset_id, data_id, slug| GraphNode {
            id: Uuid::new_v4(),
            slug,
            user_id: owner,
            data_id,
            dataset_id,
            pipeline_run_id: None,
            label: None,
            node_type: "Entity".into(),
            indexed_fields: serde_json::json!([]),
            attributes: None,
            created_at: chrono::Utc::now(),
        };
        upsert_nodes(
            &db,
            &[
                node(dataset, data, alice),
                node(dataset, data, acme),
                node(other, other_data, alice),
                node(other, other_data, acme),
            ],
        )
        .await
        .unwrap();
        let edge = GraphEdge {
            id: cognee_database::provenance_ids::provenance_edge_id(
                None, owner, dataset, data, alice, "works_at", acme,
            ),
            slug: Uuid::new_v4(),
            user_id: owner,
            data_id: data,
            dataset_id: dataset,
            pipeline_run_id: None,
            source_node_id: alice,
            destination_node_id: acme,
            relationship_name: "works_at".into(),
            label: None,
            attributes: None,
            created_at: chrono::Utc::now(),
        };
        upsert_edges(&db, &[edge]).await.unwrap();
        for id in [alice, acme] {
            graph
                .add_node_raw(serde_json::json!({"id": id.to_string(), "name": "n"}))
                .await
                .unwrap();
        }
        graph
            .add_edge(&alice.to_string(), &acme.to_string(), "works_at", None)
            .await
            .unwrap();
        Self {
            db,
            graph,
            storage,
            dataset,
            data,
        }
    }

    async fn item(
        db: &DatabaseConnection,
        storage: &MockStorage,
        owner: Uuid,
        name: &str,
    ) -> (Uuid, Uuid) {
        let dataset = Uuid::new_v4();
        ops::datasets::create_dataset(db, Dataset::new(name.to_string(), owner, None, dataset))
            .await
            .unwrap();
        let data = Uuid::new_v4();
        let location = storage
            .store(b"text", &format!("{name}.txt"))
            .await
            .unwrap();
        let row = Data::builder(
            data,
            format!("{name}.txt"),
            location,
            format!("file://{name}.txt"),
            "txt",
            "text/plain",
            format!("hash-{name}"),
            owner,
        )
        .build();
        ops::data::create_data(db, row).await.unwrap();
        ops::datasets::attach_data_to_dataset(db, dataset, data)
            .await
            .unwrap();
        (dataset, data)
    }

    fn service(&self) -> DeleteService {
        let db: Arc<dyn DeleteDb> = Arc::new(
            FailingDeleteDb::new(self.db.clone() as Arc<dyn DeleteDb>, None)
                .with_failing_tenant_lookup(),
        );
        DeleteService::new(self.storage.clone() as Arc<dyn StorageTrait>, db)
            .with_graph_db(self.graph.clone() as Arc<dyn GraphDBTrait>)
    }
}

#[tokio::test]
async fn a_failed_tenant_lookup_fails_the_delete_before_anything_goes() {
    for item_scope in [false, true] {
        let f = Fixture::new().await;
        let scope = if item_scope {
            DeleteScope::DataInDataset {
                dataset_id: f.dataset,
                data_id: f.data,
                delete_dataset_if_empty: false,
            }
        } else {
            DeleteScope::DatasetById {
                dataset_id: f.dataset,
            }
        };
        let request = DeleteRequest {
            scope,
            mode: DeleteMode::Soft,
            memory_only: false,
        };

        let err = f
            .service()
            .execute(&request)
            .await
            .expect_err("the delete fails");

        assert!(
            err.to_string().contains("ledger tenant"),
            "item scope {item_scope}: {err}"
        );
        assert_eq!(f.graph.edge_count(), 1, "item scope {item_scope}");
        assert_eq!(f.graph.node_count(), 2, "item scope {item_scope}");
        assert_eq!(
            get_edges_by_dataset(&f.db, f.dataset).await.unwrap().len(),
            1,
            "item scope {item_scope}: the rows stay for a retry"
        );
    }
}
