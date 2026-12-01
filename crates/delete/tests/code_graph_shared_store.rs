//! SDK-1705 P3: one repository in two datasets on one shared graph store.
//!
//! Known limitation shared with Python. A code node belongs to the first
//! owner that writes it (Python `remember._store_repo`,
//! `cognee/api/v1/remember/remember.py:1911-1917`: "only the first writer
//! owns the unchanged ones"). Loading the same repository in a second
//! dataset B finds the graph already holds the snapshot: the load is
//! skipped and records no ledger row. Deleting the repository from the
//! first dataset A then removes every node, B's included, because no other
//! ledger row claims them (Python `datasets.delete_data` ->
//! `delete_data_nodes_and_edges`, `cognee/api/v1/datasets/datasets.py:640`,
//! keeps only slugs another `(dataset_id, data_id)` pair owns,
//! `get_global_data_related_nodes`). Python then marks only A's remaining
//! repositories for rebuild (`datasets.py:686-691`), so B keeps complete
//! stamps and nothing rebuilds its graph.
//!
//! The ownership rule stays as in Python. Rust adds one step beyond Python:
//! on a shared store a data-item or dataset delete also marks for rebuild
//! every other dataset whose code-repository rows name the deleted
//! repository's `repo_path`
//! (`cognee_delete::code_repo_rebuild::datasets_naming_repo_paths`), so B's
//! next cognify writes its graph again.
//!
//! The graph is the mock, the ledger real in-memory SQLite, and a shell
//! script stands in for enola (the code-graph crate's
//! `tests/fixtures/bin/enola`).
#![cfg(unix)]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code — panics are acceptable failures"
)]

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use cognee_code_graph::{CodeGraphConfig, CodeGraphLedger, CodeGraphOwner, load_code_graph};
use cognee_database::{
    DatabaseConnection, DatabaseError, DatasetStorageLifecycle, DeleteDb, connect, initialize, ops,
    uuid_hex,
};
use cognee_delete::{DeleteMode, DeleteRequest, DeleteScope, DeleteService};
use cognee_graph::{GraphDBTrait, MockGraphDB};
use cognee_models::{Data, Dataset};
use cognee_storage::{MockStorage, StorageTrait};
use cognee_vector::{MockVectorDB, VectorDB};
use serde_json::{Map, Value, json};
use uuid::Uuid;

const ADD: &str = "add_pipeline";
const COGNIFY: &str = "cognify_pipeline";
const CODE_GRAPH: &str = "code_graph_pipeline";

fn config() -> CodeGraphConfig {
    let enola =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../code-graph/tests/fixtures/bin/enola");
    CodeGraphConfig {
        enola_path: enola.to_string_lossy().into_owned(),
        ..CodeGraphConfig::default()
    }
}

/// A repository directory whose fake enola run copies the `basic` snapshot.
fn repo(root: &Path) -> PathBuf {
    let repo = root.join("shop");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::write(repo.join(".fake-enola"), "snapshot:basic").unwrap();
    repo
}

/// A code-repository row for `repo` in `dataset_id`, stamped as built.
async fn repo_row(db: &DatabaseConnection, user_id: Uuid, dataset_id: Uuid, repo: &Path) -> Uuid {
    let data_id = Uuid::new_v4();
    let stamps: Map<String, Value> = [ADD, COGNIFY, CODE_GRAPH]
        .iter()
        .map(|name| {
            (
                (*name).to_string(),
                json!({ uuid_hex::to_hex(dataset_id): "DATA_ITEM_PROCESSING_COMPLETED" }),
            )
        })
        .collect();
    let mut data = Data::builder(
        data_id,
        "shop",
        format!("file://{}/manifest.json", repo.display()),
        format!("file://{}", repo.display()),
        "json",
        "application/json",
        format!("hash-{data_id}"),
        user_id,
    )
    .system_metadata(
        json!({"source": "code_repo", "repo_path": repo.to_string_lossy()}).to_string(),
    )
    .dataset_id(dataset_id)
    .build();
    data.pipeline_status = Some(Value::Object(stamps).to_string());
    ops::data::create_data(db, data).await.unwrap();
    ops::datasets::attach_data_to_dataset(db, dataset_id, data_id)
        .await
        .unwrap();
    data_id
}

/// The pipelines whose stamp for `dataset_id` the row still carries.
async fn stamps(db: &DatabaseConnection, data_id: Uuid, dataset_id: Uuid) -> BTreeSet<String> {
    let data = ops::data::get_data(db, data_id).await.unwrap().unwrap();
    let status: Value = serde_json::from_str(&data.pipeline_status.unwrap()).unwrap();
    let key = uuid_hex::to_hex(dataset_id);
    status
        .as_object()
        .unwrap()
        .iter()
        .filter(|(_, inner)| inner.get(&key).is_some())
        .map(|(name, _)| name.clone())
        .collect()
}

/// Known limitation shared with Python (see the module docs): deleting a
/// repository from dataset A removes the nodes dataset B's skipped load of
/// the same repository relied on. Rust-only: B is marked for rebuild, and
/// its next load writes the graph again. A repository at another path in a
/// third dataset is left alone.
#[tokio::test]
async fn deleting_a_repo_from_one_dataset_marks_another_dataset_that_relied_on_its_graph() {
    shared_store_delete_marks_the_other_dataset(
        |a, in_a| DeleteScope::DataInDataset {
            dataset_id: a,
            data_id: in_a,
            delete_dataset_if_empty: false,
        },
        1,
    )
    .await;
}

/// The same for deleting dataset A as a whole: its ledger rows take B's
/// nodes too, and B is marked for rebuild (Rust-only). The cleared count
/// also holds A's own row, whose stamps go with the dataset.
#[tokio::test]
async fn deleting_a_dataset_marks_another_dataset_that_relied_on_its_graph() {
    shared_store_delete_marks_the_other_dataset(
        |a, _| DeleteScope::DatasetById { dataset_id: a },
        2,
    )
    .await;
}

/// Loads one repository in datasets A and B on one graph store, runs the
/// delete `scope(a, in_a)` builds, and checks the graph, the stamps (and
/// that the delete cleared `cleared` rows' stamps) and B's rebuild.
async fn shared_store_delete_marks_the_other_dataset(
    scope: impl Fn(Uuid, Uuid) -> DeleteScope,
    cleared: usize,
) {
    let db = connect("sqlite::memory:").await.unwrap();
    initialize(&db).await.unwrap();
    let db = Arc::new(db);
    let user_id = Uuid::new_v4();
    let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
    for (id, name) in [(a, "a"), (b, "b")] {
        ops::datasets::create_dataset(&db, Dataset::new(name.into(), user_id, None, id))
            .await
            .unwrap();
    }
    let root = tempfile::tempdir().unwrap();
    let repo_path = repo(root.path());
    let in_a = repo_row(&db, user_id, a, &repo_path).await;
    let in_b = repo_row(&db, user_id, b, &repo_path).await;
    let c = Uuid::new_v4();
    ops::datasets::create_dataset(&db, Dataset::new("c".into(), user_id, None, c))
        .await
        .unwrap();
    let elsewhere = root.path().join("other");
    std::fs::create_dir_all(&elsewhere).unwrap();
    let in_c = repo_row(&db, user_id, c, &elsewhere).await;

    // One graph store for both datasets: A writes the snapshot, B's load of
    // the same snapshot is skipped and records nothing.
    let graph = Arc::new(MockGraphDB::new());
    for (dataset_id, data_id) in [(a, in_a), (b, in_b)] {
        let outcome = load_code_graph(
            graph.as_ref(),
            Some(&CodeGraphLedger {
                db: db.as_ref(),
                owner: CodeGraphOwner {
                    tenant_id: None,
                    user_id,
                    dataset_id,
                    data_id,
                    pipeline_run_id: Some(Uuid::new_v4()),
                },
            }),
            &config(),
            &repo_path,
            None,
            None,
        )
        .await
        .unwrap();
        assert_eq!(outcome.skipped, dataset_id == b);
    }
    assert!(
        ops::graph_storage::get_nodes_by_data(&db, in_b, b)
            .await
            .unwrap()
            .is_empty(),
        "B's skipped load owns no node"
    );
    let (nodes, _) = graph.get_graph_data().await.unwrap();
    assert!(!nodes.is_empty());

    let service = DeleteService::new(
        Arc::new(MockStorage::new()) as Arc<dyn StorageTrait>,
        db.clone() as Arc<dyn DeleteDb>,
    )
    .with_graph_db(graph.clone() as Arc<dyn GraphDBTrait>)
    .with_vector_db(Arc::new(MockVectorDB::new()) as Arc<dyn VectorDB>);
    let result = service
        .execute(&DeleteRequest {
            scope: scope(a, in_a),
            mode: DeleteMode::Soft,
            memory_only: false,
        })
        .await
        .unwrap();
    assert_eq!(result.deleted_data, 1);

    // The graph B relied on is gone with A's row (as in Python).
    let (nodes, edges) = graph.get_graph_data().await.unwrap();
    assert!(nodes.is_empty(), "{nodes:?}");
    assert!(edges.is_empty(), "{edges:?}");

    // Rust-only: B is marked for rebuild (Python leaves its stamps complete,
    // so its next cognify() would skip the repository). C names another
    // path and keeps its stamps.
    let set = |names: &[&str]| -> BTreeSet<String> {
        names.iter().map(|name| (*name).to_string()).collect()
    };
    assert_eq!(stamps(&db, in_b, b).await, set(&[ADD]));
    assert_eq!(stamps(&db, in_c, c).await, set(&[ADD, COGNIFY, CODE_GRAPH]));
    assert_eq!(result.cleared_pipeline_statuses, cleared);

    // B's rebuild is a full load that owns what it writes.
    let outcome = load_code_graph(
        graph.as_ref(),
        Some(&CodeGraphLedger {
            db: db.as_ref(),
            owner: CodeGraphOwner {
                tenant_id: None,
                user_id,
                dataset_id: b,
                data_id: in_b,
                pipeline_run_id: Some(Uuid::new_v4()),
            },
        }),
        &config(),
        &repo_path,
        None,
        None,
    )
    .await
    .unwrap();
    assert!(!outcome.skipped);
    let (nodes, _) = graph.get_graph_data().await.unwrap();
    assert!(!nodes.is_empty());
    assert_eq!(
        ops::graph_storage::get_nodes_by_data(&db, in_b, b)
            .await
            .unwrap()
            .len(),
        nodes.len()
    );
}

/// Per-dataset storage that has nothing to drop.
struct NoDatasetStorage;

#[async_trait::async_trait]
impl DatasetStorageLifecycle for NoDatasetStorage {
    async fn drop_dataset_storage(&self, _dataset_id: Uuid) -> Result<bool, DatabaseError> {
        Ok(false)
    }

    async fn drop_all_dataset_storage(&self) -> Result<usize, DatabaseError> {
        Ok(0)
    }
}

/// Under per-dataset storage each dataset has its own graph, so the delete
/// marks no other dataset, whatever path its rows name (Python's rule).
#[tokio::test]
async fn per_dataset_storage_marks_no_other_dataset() {
    let db = connect("sqlite::memory:").await.unwrap();
    initialize(&db).await.unwrap();
    let db = Arc::new(db);
    let user_id = Uuid::new_v4();
    let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
    for (id, name) in [(a, "a"), (b, "b")] {
        ops::datasets::create_dataset(&db, Dataset::new(name.into(), user_id, None, id))
            .await
            .unwrap();
    }
    let root = tempfile::tempdir().unwrap();
    let repo_path = repo(root.path());
    let in_a = repo_row(&db, user_id, a, &repo_path).await;
    let in_b = repo_row(&db, user_id, b, &repo_path).await;

    let result = DeleteService::new(
        Arc::new(MockStorage::new()) as Arc<dyn StorageTrait>,
        db.clone() as Arc<dyn DeleteDb>,
    )
    .with_dataset_storage(Arc::new(NoDatasetStorage))
    .execute(&DeleteRequest {
        scope: DeleteScope::DataInDataset {
            dataset_id: a,
            data_id: in_a,
            delete_dataset_if_empty: false,
        },
        mode: DeleteMode::Soft,
        memory_only: false,
    })
    .await
    .unwrap();

    assert_eq!(result.deleted_data, 1);
    assert_eq!(result.cleared_pipeline_statuses, 0);
    assert_eq!(
        stamps(&db, in_b, b).await,
        [ADD, COGNIFY, CODE_GRAPH]
            .iter()
            .map(|name| (*name).to_string())
            .collect()
    );
}
