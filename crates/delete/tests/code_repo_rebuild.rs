//! SDK-1705 P2: which `pipeline_status` stamps a delete changes.
//!
//! - A data-item delete changes no other row's stamps, except that deleting
//!   a code repository from a dataset that survives marks the dataset's
//!   other code repositories for rebuild: their `cognify_pipeline` and
//!   `code_graph_pipeline` stamps go (Python `datasets.delete_data`:
//!   `if not dataset_deleted and was_code_repo:
//!   mark_dataset_code_repos_for_rebuild(dataset)`).
//! - A memory-only forget of one item resets that item's
//!   `indexing_pipeline` and `cognify_pipeline` stamps only (Python
//!   `forget._forget_data_memory`).
//!
//! Python specs: `tests/unit/tasks/code_graph/test_cluster.py`
//! (`test_delete_marks_the_remaining_repositories_for_the_next_cognify`),
//! `tests/test_code_graph_e2e.py` (step 3b: after `forget(data_id)` of a
//! cluster member the survivor is pending), and
//! `tests/unit/api/v1/forget/test_forget_memory_only.py`
//! (`test_forget_data_memory_clears_graph_and_resets_pipeline`).
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code — panics are acceptable failures"
)]
use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;

use cognee_database::{self as database, DatabaseConnection, DeleteDb, ops, uuid_hex};
use cognee_delete::{DeleteMode, DeleteRequest, DeleteScope, DeleteService};
use cognee_models::{Data, Dataset};
use cognee_storage::{MockStorage, StorageTrait};
use serde_json::{Map, Value, json};
use uuid::Uuid;

const ADD: &str = "add_pipeline";
const INDEXING: &str = "indexing_pipeline";
const COGNIFY: &str = "cognify_pipeline";
const CODE_GRAPH: &str = "code_graph_pipeline";
const COMPLETED: &str = "DATA_ITEM_PROCESSING_COMPLETED";

async fn setup() -> (Arc<DatabaseConnection>, DeleteService) {
    let db = database::connect("sqlite::memory:").await.unwrap();
    database::initialize(&db).await.unwrap();
    let db = Arc::new(db);
    let svc = DeleteService::new(
        Arc::new(MockStorage::new()) as Arc<dyn StorageTrait>,
        db.clone() as Arc<dyn DeleteDb>,
    );
    (db, svc)
}

async fn dataset(db: &DatabaseConnection, owner: Uuid, name: &str) -> Uuid {
    let ds = Dataset::new(name.to_string(), owner, None, Uuid::new_v4());
    let id = ds.id;
    ops::datasets::create_dataset(db, ds).await.unwrap();
    id
}

/// A `pipeline_status` with each of `stamps` completed for each of
/// `datasets`.
fn status(stamps: &[&str], datasets: &[Uuid]) -> String {
    let mut top = Map::new();
    for stamp in stamps {
        let inner: Map<String, Value> = datasets
            .iter()
            .map(|id| (uuid_hex::to_hex(*id), Value::from(COMPLETED)))
            .collect();
        top.insert((*stamp).to_string(), Value::Object(inner));
    }
    Value::Object(top).to_string()
}

/// A row of `dataset_id` with `system_metadata` and the given stamps for
/// the dataset.
async fn row(
    db: &DatabaseConnection,
    owner: Uuid,
    dataset_id: Uuid,
    system_metadata: Option<Value>,
    stamps: &[&str],
) -> Uuid {
    let data_id = Uuid::new_v4();
    let mut builder = Data::builder(
        data_id,
        "item",
        format!("file:///nowhere/{data_id}.txt"),
        format!("file:///nowhere/{data_id}.txt"),
        "txt",
        "text/plain",
        format!("hash-{data_id}"),
        owner,
    )
    .dataset_id(dataset_id);
    if let Some(metadata) = system_metadata {
        builder = builder.system_metadata(metadata.to_string());
    }
    let mut data = builder.build();
    data.pipeline_status = Some(status(stamps, &[dataset_id]));
    ops::data::create_data(db, data).await.unwrap();
    ops::datasets::attach_data_to_dataset(db, dataset_id, data_id)
        .await
        .unwrap();
    data_id
}

/// A code-repository row (`source == "code_repo"`) stamped as built.
async fn repo_row(db: &DatabaseConnection, owner: Uuid, dataset_id: Uuid, repo: &Path) -> Uuid {
    row(
        db,
        owner,
        dataset_id,
        Some(json!({"source": "code_repo", "repo_path": repo.to_string_lossy()})),
        &[ADD, COGNIFY, CODE_GRAPH],
    )
    .await
}

/// A plain text row stamped as cognified.
async fn text_row(db: &DatabaseConnection, owner: Uuid, dataset_id: Uuid) -> Uuid {
    row(db, owner, dataset_id, None, &[ADD, COGNIFY]).await
}

/// The pipelines whose stamp for `dataset_id` the row still carries.
async fn stamps(db: &DatabaseConnection, data_id: Uuid, dataset_id: Uuid) -> BTreeSet<String> {
    let data = ops::data::get_data(db, data_id).await.unwrap().unwrap();
    let Some(status) = data.pipeline_status else {
        return BTreeSet::new();
    };
    let status: Value = serde_json::from_str(&status).unwrap();
    let keys = [uuid_hex::to_hex(dataset_id), dataset_id.to_string()];
    status
        .as_object()
        .unwrap()
        .iter()
        .filter(|(_, inner)| keys.iter().any(|key| inner.get(key).is_some()))
        .map(|(name, _)| name.clone())
        .collect()
}

fn set(names: &[&str]) -> BTreeSet<String> {
    names.iter().map(|name| (*name).to_string()).collect()
}

fn delete_item(dataset_id: Uuid, data_id: Uuid, delete_dataset_if_empty: bool) -> DeleteRequest {
    DeleteRequest {
        scope: DeleteScope::DataInDataset {
            dataset_id,
            data_id,
            delete_dataset_if_empty,
        },
        mode: DeleteMode::Soft,
        memory_only: false,
    }
}

/// Deleting one of two code repositories drops the survivor's
/// `cognify_pipeline` and `code_graph_pipeline` stamps (its add stamp stays)
/// and touches no non-code row. py: test_delete_marks_the_remaining_repositories_for_the_next_cognify,
/// test_code_graph_e2e step 3b.
#[tokio::test]
async fn deleting_a_code_repo_marks_the_remaining_repos_for_rebuild() {
    let (db, svc) = setup().await;
    let root = tempfile::tempdir().unwrap();
    let owner = Uuid::new_v4();
    let ds = dataset(&db, owner, "code").await;
    let deleted = repo_row(&db, owner, ds, &root.path().join("golf")).await;
    let survivor = repo_row(&db, owner, ds, &root.path().join("ui")).await;
    let text = text_row(&db, owner, ds).await;

    let result = svc.execute(&delete_item(ds, deleted, false)).await.unwrap();

    assert_eq!(result.deleted_data, 1);
    assert_eq!(result.deleted_datasets, 0);
    assert_eq!(stamps(&db, survivor, ds).await, set(&[ADD]));
    assert_eq!(
        stamps(&db, text, ds).await,
        set(&[ADD, COGNIFY]),
        "only code-repository rows are marked"
    );
    assert_eq!(
        result.cleared_pipeline_statuses, 1,
        "the one marked survivor"
    );
}

/// Deleting a non-code item leaves every other row's stamps alone, code
/// repositories included (Python marks only when `was_code_repo`).
#[tokio::test]
async fn deleting_a_non_code_item_clears_no_other_rows_stamps() {
    let (db, svc) = setup().await;
    let root = tempfile::tempdir().unwrap();
    let owner = Uuid::new_v4();
    let ds = dataset(&db, owner, "mixed").await;
    let deleted = text_row(&db, owner, ds).await;
    let other_text = text_row(&db, owner, ds).await;
    let repo = repo_row(&db, owner, ds, &root.path().join("golf")).await;

    let result = svc.execute(&delete_item(ds, deleted, false)).await.unwrap();

    assert_eq!(result.deleted_data, 1);
    assert_eq!(stamps(&db, other_text, ds).await, set(&[ADD, COGNIFY]));
    assert_eq!(
        stamps(&db, repo, ds).await,
        set(&[ADD, COGNIFY, CODE_GRAPH])
    );
    assert_eq!(result.cleared_pipeline_statuses, 0);
}

/// Deleting the last code repository with `delete_dataset_if_empty` deletes
/// the dataset and marks nothing (Python: `if not dataset_deleted`); a code
/// repository of another dataset keeps its stamps.
#[tokio::test]
async fn deleting_a_code_repo_with_its_dataset_marks_nothing() {
    let (db, svc) = setup().await;
    let root = tempfile::tempdir().unwrap();
    let owner = Uuid::new_v4();
    let ds = dataset(&db, owner, "only").await;
    let other_ds = dataset(&db, owner, "other").await;
    let deleted = repo_row(&db, owner, ds, &root.path().join("golf")).await;
    let elsewhere = repo_row(&db, owner, other_ds, &root.path().join("ui")).await;

    let result = svc.execute(&delete_item(ds, deleted, true)).await.unwrap();

    assert_eq!(result.deleted_datasets, 1);
    assert_eq!(result.deleted_data, 1);
    assert_eq!(
        result.cleared_pipeline_statuses, 1,
        "only the deleted dataset's own row, cleared before it went"
    );
    assert_eq!(
        stamps(&db, elsewhere, other_ds).await,
        set(&[ADD, COGNIFY, CODE_GRAPH])
    );
}

/// A memory-only forget of one item resets its `indexing_pipeline` and
/// `cognify_pipeline` stamps for the dataset and nothing else: the add and
/// `code_graph_pipeline` stamps, the stamps for another dataset and the
/// other rows' stamps stay, and no code repository is marked for rebuild.
/// py: test_forget_data_memory_clears_graph_and_resets_pipeline.
#[tokio::test]
async fn memory_only_item_forget_resets_indexing_and_cognify_stamps_only() {
    let (db, svc) = setup().await;
    let root = tempfile::tempdir().unwrap();
    let owner = Uuid::new_v4();
    let ds = dataset(&db, owner, "code").await;
    let other_ds = Uuid::new_v4();
    let forgotten = row(
        &db,
        owner,
        ds,
        Some(
            json!({"source": "code_repo", "repo_path": root.path().join("golf").to_string_lossy()}),
        ),
        &[ADD, INDEXING, COGNIFY, CODE_GRAPH],
    )
    .await;
    // The same row also carries stamps for another dataset.
    let mut data = ops::data::get_data(&db, forgotten).await.unwrap().unwrap();
    data.pipeline_status = Some(status(
        &[ADD, INDEXING, COGNIFY, CODE_GRAPH],
        &[ds, other_ds],
    ));
    ops::data::update_data(&db, data).await.unwrap();
    let sibling = repo_row(&db, owner, ds, &root.path().join("ui")).await;

    let result = svc
        .execute(&DeleteRequest {
            memory_only: true,
            ..delete_item(ds, forgotten, false)
        })
        .await
        .unwrap();

    assert_eq!(result.deleted_data, 0);
    assert_eq!(stamps(&db, forgotten, ds).await, set(&[ADD, CODE_GRAPH]));
    assert_eq!(
        stamps(&db, forgotten, other_ds).await,
        set(&[ADD, INDEXING, COGNIFY, CODE_GRAPH]),
        "another dataset's stamps stay"
    );
    assert_eq!(
        stamps(&db, sibling, ds).await,
        set(&[ADD, COGNIFY, CODE_GRAPH]),
        "a memory-only forget marks no repository for rebuild"
    );
    assert_eq!(result.cleared_pipeline_statuses, 1);
}
