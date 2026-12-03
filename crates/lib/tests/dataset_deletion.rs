#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code — panics are acceptable failures"
)]
use std::sync::Arc;

use cognee::add::HashAlgorithm;
use cognee::add::build_add_pipeline;
use cognee::api::{ApiError, DatasetRef, ForgetTarget, forget};
use cognee::core::{NoopWatcher, Value, execute};
use cognee::database::{DeleteDb, IngestDb, ops};
use cognee::delete::{DeleteMode, DeleteRequest, DeleteScope, DeleteService};
use cognee::models::{Data, DataInput, Dataset};
use cognee::storage::StorageTrait;
use cognee_test_utils::{MockStorage, test_task_context};
use uuid::Uuid;

/// Downcast an `Arc<dyn Value>` to `&T` by going through the vtable.
fn downcast_ref<T: 'static>(v: &Arc<dyn Value>) -> &T {
    (**v)
        .as_any()
        .downcast_ref::<T>()
        .unwrap_or_else(|| panic!("expected {}", std::any::type_name::<T>()))
}

/// Run the add pipeline for one text input and return the resulting `Data`.
async fn add_text_to_dataset(
    storage: &Arc<dyn StorageTrait>,
    db: &Arc<cognee::database::DatabaseConnection>,
    ctx: &Arc<cognee::core::TaskContext>,
    dataset_name: &str,
    text: &str,
    owner_id: Uuid,
) -> Data {
    let pipeline = build_add_pipeline(
        Arc::clone(storage),
        db.clone() as Arc<dyn IngestDb>,
        HashAlgorithm::default(),
        dataset_name,
        owner_id,
        None,
    );

    let inputs: Vec<Arc<dyn Value>> = vec![Arc::new(DataInput::Text(text.to_string()))];
    let results = execute(&pipeline, inputs, Arc::clone(ctx), &NoopWatcher)
        .await
        .unwrap();
    assert_eq!(results.len(), 1);
    downcast_ref::<Data>(&results[0]).clone()
}

/// Seed one dataset + one data item (using `MockStorage::store`, which writes
/// to the in-memory HashMap), attach them, and return `(dataset_id, data_id,
/// storage_location)`.
///
/// This mirrors the helper in `crates/delete/src/lib.rs` tests.
async fn seed_dataset_with_data(
    db: &cognee::database::DatabaseConnection,
    storage: &MockStorage,
    owner_id: Uuid,
    dataset_name: &str,
) -> (Uuid, Uuid, String) {
    let dataset = Dataset::new(dataset_name.to_string(), owner_id, None, Uuid::new_v4());
    let dataset_id = dataset.id;
    ops::datasets::create_dataset(db, dataset).await.unwrap();

    let location = storage.store(b"test content", "test.txt").await.unwrap();

    let data_id = Uuid::new_v4();
    let data = Data::builder(
        data_id,
        "test.txt",
        &location,
        "file://test.txt",
        "txt",
        "text/plain",
        "hash_placeholder",
        owner_id,
    )
    .build();
    ops::data::create_data(db, data).await.unwrap();
    ops::datasets::attach_data_to_dataset(db, dataset_id, data_id)
        .await
        .unwrap();

    (dataset_id, data_id, location)
}

// ---------------------------------------------------------------------------
// G1.1 — dataset deletion removes data records
// ---------------------------------------------------------------------------

#[tokio::test]
async fn dataset_deletion_removes_data_records() {
    let (_handle, ctx, db) = test_task_context().await;
    let storage = Arc::new(MockStorage::new());
    let owner_id = Uuid::new_v4();

    let data = add_text_to_dataset(
        &(storage.clone() as Arc<dyn StorageTrait>),
        &db,
        &ctx,
        "del_ds",
        "content to delete",
        owner_id,
    )
    .await;

    // Verify the data record exists before deletion.
    let found = ops::data::get_data(&db, data.id).await.unwrap();
    assert!(found.is_some(), "data record should exist before deletion");

    // Delete the dataset via DeleteService.
    let svc = DeleteService::new(
        storage.clone() as Arc<dyn StorageTrait>,
        db.clone() as Arc<dyn DeleteDb>,
    );
    let result = svc
        .execute(&DeleteRequest {
            scope: DeleteScope::Dataset {
                owner_id,
                dataset_name: "del_ds".to_string(),
                tenant_id: None,
            },
            mode: DeleteMode::Soft,
            memory_only: false,
        })
        .await
        .expect("delete should succeed");

    assert_eq!(result.deleted_datasets, 1);
    assert_eq!(result.deleted_data, 1);

    // Verify the data record is gone.
    let gone = ops::data::get_data(&db, data.id).await.unwrap();
    assert!(gone.is_none(), "data record should be gone after deletion");
}

// ---------------------------------------------------------------------------
// G1.2 — dataset deletion removes storage files
// ---------------------------------------------------------------------------

#[tokio::test]
async fn dataset_deletion_removes_storage_files() {
    let (_handle, _ctx, db) = test_task_context().await;
    let storage = Arc::new(MockStorage::new());
    let owner_id = Uuid::new_v4();

    let (_dataset_id, data_id, location) =
        seed_dataset_with_data(&db, &storage, owner_id, "storage_ds").await;

    // Verify the storage file exists before deletion.
    assert!(
        storage.exists(&location).await.unwrap(),
        "storage file should exist before deletion"
    );

    // Delete the dataset.
    let svc = DeleteService::new(
        storage.clone() as Arc<dyn StorageTrait>,
        db.clone() as Arc<dyn DeleteDb>,
    );
    let result = svc
        .execute(&DeleteRequest {
            scope: DeleteScope::Dataset {
                owner_id,
                dataset_name: "storage_ds".to_string(),
                tenant_id: None,
            },
            mode: DeleteMode::Soft,
            memory_only: false,
        })
        .await
        .expect("delete should succeed");

    assert_eq!(result.deleted_datasets, 1);
    assert_eq!(result.deleted_data, 1);
    assert_eq!(result.deleted_storage_files, 1);

    // Verify the storage file is gone.
    assert!(
        !storage.exists(&location).await.unwrap(),
        "storage file should be removed after deletion"
    );

    // Verify the data record is also gone.
    let gone = ops::data::get_data(&db, data_id).await.unwrap();
    assert!(gone.is_none(), "data record should be gone after deletion");
}

/// A `Binary` add stores the upload and its extracted text; deleting the
/// dataset removes both files.
#[tokio::test]
async fn dataset_deletion_removes_a_binary_upload_and_its_text() {
    let (_handle, ctx, db) = test_task_context().await;
    let temp_dir = tempfile::tempdir().unwrap();
    let storage: Arc<dyn StorageTrait> = Arc::new(cognee::storage::LocalStorage::new(
        temp_dir.path().to_path_buf(),
    ));
    let owner_id = Uuid::new_v4();
    let pipeline = build_add_pipeline(
        Arc::clone(&storage),
        db.clone() as Arc<dyn IngestDb>,
        HashAlgorithm::default(),
        "binary_ds",
        owner_id,
        None,
    );
    let inputs: Vec<Arc<dyn Value>> = vec![Arc::new(DataInput::Binary {
        data: b"an uploaded note".to_vec(),
        name: "notes.txt".into(),
    })];
    let results = execute(&pipeline, inputs, Arc::clone(&ctx), &NoopWatcher)
        .await
        .unwrap();
    let data = downcast_ref::<Data>(&results[0]).clone();

    let on_disk = |uri: &str| std::path::Path::new(uri.strip_prefix("file://").unwrap()).exists();
    assert_ne!(data.original_data_location, data.raw_data_location);
    assert!(
        on_disk(&data.original_data_location),
        "the upload is stored"
    );
    assert!(on_disk(&data.raw_data_location), "the text is stored");

    let svc = DeleteService::new(storage, db.clone() as Arc<dyn DeleteDb>);
    let result = svc
        .execute(&DeleteRequest {
            scope: DeleteScope::Dataset {
                owner_id,
                dataset_name: "binary_ds".to_string(),
                tenant_id: None,
            },
            mode: DeleteMode::Soft,
            memory_only: false,
        })
        .await
        .expect("delete should succeed");

    assert_eq!(result.deleted_storage_files, 2);
    assert!(
        !on_disk(&data.original_data_location),
        "the upload is removed"
    );
    assert!(!on_disk(&data.raw_data_location), "the text is removed");
    assert!(
        !temp_dir.path().join(&data.content_hash).exists(),
        "the upload's emptied folder is removed"
    );
}

// ---------------------------------------------------------------------------
// G1.3 — shared data preserved on partial delete
// ---------------------------------------------------------------------------

#[tokio::test]
async fn shared_data_preserved_on_partial_delete() {
    let (_handle, _ctx, db) = test_task_context().await;
    let storage = Arc::new(MockStorage::new());
    let owner_id = Uuid::new_v4();

    // Two datasets, each with its own dataset-scoped row of the same
    // content; both rows point at one stored file.
    let ds_a = Dataset::new("dataset_A".to_string(), owner_id, None, Uuid::new_v4());
    let ds_b = Dataset::new("dataset_B".to_string(), owner_id, None, Uuid::new_v4());
    let ds_a_id = ds_a.id;
    let ds_b_id = ds_b.id;
    ops::datasets::create_dataset(&db, ds_a).await.unwrap();
    ops::datasets::create_dataset(&db, ds_b).await.unwrap();

    let location = storage
        .store(b"shared content", "shared.txt")
        .await
        .unwrap();
    let data_id = Uuid::new_v4();
    let a_row_id = Uuid::new_v4();
    for (row_id, dataset_id) in [(a_row_id, ds_a_id), (data_id, ds_b_id)] {
        let data = Data::builder(
            row_id,
            "shared.txt",
            &location,
            "file://shared.txt",
            "txt",
            "text/plain",
            "shared_hash",
            owner_id,
        )
        .dataset_id(dataset_id)
        .build();
        ops::data::create_data(&db, data).await.unwrap();
    }

    // Delete dataset A only.
    let svc = DeleteService::new(
        storage.clone() as Arc<dyn StorageTrait>,
        db.clone() as Arc<dyn DeleteDb>,
    );
    let result = svc
        .execute(&DeleteRequest {
            scope: DeleteScope::Dataset {
                owner_id,
                dataset_name: "dataset_A".to_string(),
                tenant_id: None,
            },
            mode: DeleteMode::Soft,
            memory_only: false,
        })
        .await
        .expect("delete should succeed");

    assert_eq!(result.deleted_datasets, 1);
    assert_eq!(result.deleted_data, 1, "dataset_A's own row is deleted");
    assert!(ops::data::get_data(&db, a_row_id).await.unwrap().is_none());

    // dataset_B's row should still exist.
    let still_exists = ops::data::get_data(&db, data_id).await.unwrap();
    assert!(
        still_exists.is_some(),
        "data record should survive because dataset_B still references it"
    );

    // The storage file should still exist.
    assert!(
        storage.exists(&location).await.unwrap(),
        "storage file should survive because data is still referenced"
    );
}

// ---------------------------------------------------------------------------
// FP2.1 — delete_dataset_if_empty=false preserves dataset
// ---------------------------------------------------------------------------

#[tokio::test]
async fn delete_data_with_dataset_if_empty_false_preserves_dataset() {
    let (_handle, _ctx, db) = test_task_context().await;
    let storage = Arc::new(MockStorage::new());
    let owner_id = Uuid::new_v4();

    let (_dataset_id, data_id, _location) =
        seed_dataset_with_data(&db, &storage, owner_id, "keep_ds").await;

    // Delete the data item with delete_dataset_if_empty = false.
    let svc = DeleteService::new(
        storage.clone() as Arc<dyn StorageTrait>,
        db.clone() as Arc<dyn DeleteDb>,
    );
    let result = svc
        .execute(&DeleteRequest {
            scope: DeleteScope::Data {
                owner_id,
                data_id,
                dataset_name: Some("keep_ds".to_string()),
                delete_dataset_if_empty: false,
                tenant_id: None,
            },
            mode: DeleteMode::Soft,
            memory_only: false,
        })
        .await
        .expect("delete should succeed");

    // Data should be deleted.
    assert_eq!(result.deleted_data, 1);

    // The data record should be gone.
    let gone = ops::data::get_data(&db, data_id).await.unwrap();
    assert!(gone.is_none(), "data record should be gone after deletion");

    // Dataset should still exist because delete_dataset_if_empty was false.
    assert_eq!(
        result.deleted_datasets, 0,
        "dataset should NOT be deleted when delete_dataset_if_empty is false"
    );
    let ds = ops::datasets::get_dataset_by_name_in_tenant(&db, "keep_ds", owner_id, None)
        .await
        .unwrap();
    assert!(
        ds.is_some(),
        "dataset should survive when delete_dataset_if_empty is false"
    );

    // Dataset should have zero data items.
    let remaining = ops::datasets::get_dataset_data(&db, _dataset_id)
        .await
        .unwrap();
    assert_eq!(
        remaining.len(),
        0,
        "dataset should have zero data items after data deletion"
    );
}

// ---------------------------------------------------------------------------
// FP2.2 — delete_dataset_if_empty=true removes dataset
// ---------------------------------------------------------------------------

#[tokio::test]
async fn delete_data_with_dataset_if_empty_true_removes_dataset() {
    let (_handle, _ctx, db) = test_task_context().await;
    let storage = Arc::new(MockStorage::new());
    let owner_id = Uuid::new_v4();

    let (_dataset_id, data_id, _location) =
        seed_dataset_with_data(&db, &storage, owner_id, "remove_ds").await;

    // Delete the data item with delete_dataset_if_empty = true.
    let svc = DeleteService::new(
        storage.clone() as Arc<dyn StorageTrait>,
        db.clone() as Arc<dyn DeleteDb>,
    );
    let result = svc
        .execute(&DeleteRequest {
            scope: DeleteScope::Data {
                owner_id,
                data_id,
                dataset_name: Some("remove_ds".to_string()),
                delete_dataset_if_empty: true,
                tenant_id: None,
            },
            mode: DeleteMode::Soft,
            memory_only: false,
        })
        .await
        .expect("delete should succeed");

    // Data should be deleted.
    assert_eq!(result.deleted_data, 1);

    // The data record should be gone.
    let gone = ops::data::get_data(&db, data_id).await.unwrap();
    assert!(gone.is_none(), "data record should be gone after deletion");

    // Dataset should also be deleted because it became empty.
    assert!(
        result.deleted_datasets >= 1,
        "dataset should be deleted when delete_dataset_if_empty is true and dataset is empty"
    );
    let ds = ops::datasets::get_dataset_by_name_in_tenant(&db, "remove_ds", owner_id, None)
        .await
        .unwrap();
    assert!(
        ds.is_none(),
        "dataset should be gone when delete_dataset_if_empty is true"
    );
}

// ---------------------------------------------------------------------------
// FP2.3 — delete_dataset_if_empty=true preserves non-empty dataset
// ---------------------------------------------------------------------------

#[tokio::test]
async fn delete_data_with_dataset_if_empty_true_preserves_non_empty_dataset() {
    let (_handle, _ctx, db) = test_task_context().await;
    let storage = Arc::new(MockStorage::new());
    let owner_id = Uuid::new_v4();

    // Seed one dataset with one data item via the helper.
    let (dataset_id, data_id_1, _location_1) =
        seed_dataset_with_data(&db, &storage, owner_id, "two_item_ds").await;

    // Add a second data item to the same dataset manually.
    let location_2 = storage
        .store(b"second content", "second.txt")
        .await
        .unwrap();
    let data_id_2 = Uuid::new_v4();
    let data_2 = Data::builder(
        data_id_2,
        "second.txt",
        &location_2,
        "file://second.txt",
        "txt",
        "text/plain",
        "hash_second",
        owner_id,
    )
    .build();
    ops::data::create_data(&db, data_2).await.unwrap();
    ops::datasets::attach_data_to_dataset(&db, dataset_id, data_id_2)
        .await
        .unwrap();

    // Verify dataset has two data items before deletion.
    let before = ops::datasets::get_dataset_data(&db, dataset_id)
        .await
        .unwrap();
    assert_eq!(
        before.len(),
        2,
        "dataset should have two data items before deletion"
    );

    // Delete only the first data item with delete_dataset_if_empty = true.
    let svc = DeleteService::new(
        storage.clone() as Arc<dyn StorageTrait>,
        db.clone() as Arc<dyn DeleteDb>,
    );
    let result = svc
        .execute(&DeleteRequest {
            scope: DeleteScope::Data {
                owner_id,
                data_id: data_id_1,
                dataset_name: Some("two_item_ds".to_string()),
                delete_dataset_if_empty: true,
                tenant_id: None,
            },
            mode: DeleteMode::Soft,
            memory_only: false,
        })
        .await
        .expect("delete should succeed");

    // First data item should be deleted.
    assert_eq!(result.deleted_data, 1);
    let gone = ops::data::get_data(&db, data_id_1).await.unwrap();
    assert!(gone.is_none(), "first data record should be gone");

    // Dataset should survive because the second data item is still present.
    assert_eq!(
        result.deleted_datasets, 0,
        "dataset should NOT be deleted because it still has data"
    );
    let ds = ops::datasets::get_dataset_by_name_in_tenant(&db, "two_item_ds", owner_id, None)
        .await
        .unwrap();
    assert!(
        ds.is_some(),
        "dataset should survive because it still has one data item"
    );

    // Remaining data count should be 1.
    let remaining = ops::datasets::get_dataset_data(&db, dataset_id)
        .await
        .unwrap();
    assert_eq!(
        remaining.len(),
        1,
        "dataset should have exactly one remaining data item"
    );

    // The remaining item should be the second one.
    assert_eq!(
        remaining[0].id, data_id_2,
        "remaining data should be the second item"
    );
}

// ---------------------------------------------------------------------------
// forget() API — resolve dataset by UUID
// ---------------------------------------------------------------------------

#[tokio::test]
async fn forget_by_dataset_uuid_succeeds() {
    let (_handle, _ctx, db) = test_task_context().await;
    let storage = Arc::new(MockStorage::new());
    let owner_id = Uuid::new_v4();

    let (dataset_id, data_id, _location) =
        seed_dataset_with_data(&db, &storage, owner_id, "uuid_ds").await;

    // Build a DeleteService.
    let svc = DeleteService::new(
        storage.clone() as Arc<dyn StorageTrait>,
        db.clone() as Arc<dyn DeleteDb>,
    );

    // Call the forget() API with DatasetRef::Id(dataset_id).
    let db_ref: Arc<dyn IngestDb> = db.clone();
    let result = forget(
        ForgetTarget::Dataset {
            dataset: DatasetRef::Id(dataset_id),
        },
        owner_id,
        None,
        &svc,
        Some(db_ref.as_ref()),
    )
    .await
    .expect("forget should succeed with DatasetRef::Id");

    assert_eq!(result.delete_result.deleted_datasets, 1);
    assert_eq!(result.delete_result.deleted_data, 1);
    assert!(
        result.target.starts_with("dataset:"),
        "label must include resolved name, got {:?}",
        result.target
    );

    // Data record should be gone.
    let gone = ops::data::get_data(&db, data_id).await.unwrap();
    assert!(gone.is_none(), "data record should be removed");
}

#[tokio::test]
async fn forget_by_dataset_uuid_missing_returns_err() {
    let (_handle, _ctx, db) = test_task_context().await;
    let storage = Arc::new(MockStorage::new());
    let owner_id = Uuid::new_v4();

    // Random UUID that does not correspond to any dataset.
    let missing_id = Uuid::new_v4();

    let svc = DeleteService::new(
        storage.clone() as Arc<dyn StorageTrait>,
        db.clone() as Arc<dyn DeleteDb>,
    );

    let db_ref: Arc<dyn IngestDb> = db.clone();
    let result = forget(
        ForgetTarget::Dataset {
            dataset: DatasetRef::Id(missing_id),
        },
        owner_id,
        None,
        &svc,
        Some(db_ref.as_ref()),
    )
    .await;

    match result {
        Err(ApiError::InvalidArgument(msg)) => {
            assert!(
                msg.contains(&missing_id.to_string()),
                "error message should reference the missing UUID, got: {msg}"
            );
        }
        Ok(_) => panic!("forget should have returned InvalidArgument"),
        Err(other) => panic!("expected InvalidArgument, got {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// forget() resolves dataset references in the caller's tenant (strict,
// `None` ⇔ tenant-less; Python `get_dataset_ids.py:30-34@37f788bd2`) and
// deletes by id.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn forget_resolves_dataset_names_and_ids_in_the_callers_tenant() {
    let (_handle, _ctx, db) = test_task_context().await;
    let storage = Arc::new(MockStorage::new());
    let owner_id = Uuid::new_v4();
    let t1 = Uuid::new_v4();

    // "same" in T1 first (an unordered tenant-less lookup tends to return
    // it), then a tenant-less "same".
    let in_t1 = ops::datasets::create_dataset(
        &db,
        Dataset::new("same".into(), owner_id, Some(t1), Uuid::new_v4()),
    )
    .await
    .unwrap();
    let (untenanted, data_u, _) = seed_dataset_with_data(&db, &storage, owner_id, "same").await;

    let svc = DeleteService::new(
        storage.clone() as Arc<dyn StorageTrait>,
        db.clone() as Arc<dyn DeleteDb>,
    );
    let db_ref: Arc<dyn IngestDb> = db.clone();

    // By id: a T1 dataset is not reachable from a tenant-less caller.
    match forget(
        ForgetTarget::Dataset {
            dataset: DatasetRef::Id(in_t1.id),
        },
        owner_id,
        None,
        &svc,
        Some(db_ref.as_ref()),
    )
    .await
    {
        Err(ApiError::InvalidArgument(_)) => {}
        other => panic!("expected InvalidArgument, got {other:?}"),
    }

    // By name, tenant-less: the item and then the tenant-less dataset go.
    forget(
        ForgetTarget::Item {
            data_id: data_u,
            dataset: DatasetRef::Name("same".into()),
        },
        owner_id,
        None,
        &svc,
        Some(db_ref.as_ref()),
    )
    .await
    .expect("item in the tenant-less \"same\"");
    assert!(ops::data::get_data(&db, data_u).await.unwrap().is_none());
    let result = forget(
        ForgetTarget::Dataset {
            dataset: DatasetRef::Name("same".into()),
        },
        owner_id,
        None,
        &svc,
        Some(db_ref.as_ref()),
    )
    .await
    .expect("tenant-less \"same\"");
    assert_eq!(result.delete_result.deleted_datasets, 1);
    assert!(
        ops::datasets::get_dataset(&db, untenanted)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        ops::datasets::get_dataset(&db, in_t1.id)
            .await
            .unwrap()
            .is_some(),
        "the same-named T1 dataset must survive a tenant-less forget"
    );

    // No tenant-less "same" is left: not found, T1 still untouched.
    assert!(matches!(
        forget(
            ForgetTarget::Dataset {
                dataset: DatasetRef::Name("same".into()),
            },
            owner_id,
            None,
            &svc,
            Some(db_ref.as_ref()),
        )
        .await,
        Err(ApiError::InvalidArgument(_))
    ));
    assert!(
        ops::datasets::get_dataset(&db, in_t1.id)
            .await
            .unwrap()
            .is_some()
    );

    // In T1 the name resolves to the T1 row.
    forget(
        ForgetTarget::Dataset {
            dataset: DatasetRef::Name("same".into()),
        },
        owner_id,
        Some(t1),
        &svc,
        Some(db_ref.as_ref()),
    )
    .await
    .expect("\"same\" in T1");
    assert!(
        ops::datasets::get_dataset(&db, in_t1.id)
            .await
            .unwrap()
            .is_none()
    );
}

// ---------------------------------------------------------------------------
// SDK-1566 — `empty_dataset` / `delete_all` run Soft: no orphan sweep
// ---------------------------------------------------------------------------

/// One shared store holding a dataset with one document whose ledger names
/// `Paris` (Entity) and `City` (EntityType), plus a stray `Stray -is_a-> Thing`
/// pair no ledger row names — what old data, a failed delete or a write from
/// outside cognee leaves. Both stray nodes are degree-one, so a hard delete's
/// sweep removes them; a soft delete keeps them, as Python does.
mod soft_dataset_deletes {
    use std::collections::HashMap;
    use std::sync::Arc;

    use cognee::api::{DatasetDb, DatasetManager};
    use cognee::database::{DatabaseConnection, DeleteDb, GraphNode, ops};
    use cognee::delete::{DeleteMode, DeleteRequest, DeleteScope, DeleteService};
    use cognee::models::{Data, Dataset, Entity, EntityType};
    use cognee::storage::StorageTrait;
    use cognee_graph::GraphDBTrait;
    use cognee_test_utils::{MockGraphDB, MockStorage, MockVectorDB};
    use cognee_vector::{VectorDB, VectorPoint};
    use serde_json::json;
    use uuid::Uuid;

    struct Store {
        db: Arc<DatabaseConnection>,
        storage: Arc<MockStorage>,
        graph_db: Arc<MockGraphDB>,
        vector_db: Arc<MockVectorDB>,
        owner_id: Uuid,
        dataset_id: Uuid,
    }

    fn paris() -> Uuid {
        Entity::id_for("Paris")
    }
    fn city() -> Uuid {
        EntityType::id_for("city")
    }
    fn stray() -> Uuid {
        Entity::id_for("Stray")
    }
    fn thing() -> Uuid {
        EntityType::id_for("thing")
    }

    impl Store {
        async fn new() -> Self {
            let conn = cognee::database::connect("sqlite::memory:").await.unwrap();
            cognee::database::initialize(&conn).await.unwrap();
            let store = Self {
                db: Arc::new(conn),
                storage: Arc::new(MockStorage::new()),
                graph_db: Arc::new(MockGraphDB::new()),
                vector_db: Arc::new(MockVectorDB::new()),
                owner_id: Uuid::new_v4(),
                dataset_id: Uuid::new_v4(),
            };
            store.seed_dataset().await;
            store.add_node(stray(), "Entity", "Stray").await;
            store.add_node(thing(), "EntityType", "thing").await;
            store
                .graph_db
                .add_edge(&stray().to_string(), &thing().to_string(), "is_a", None)
                .await
                .unwrap();
            assert!(store.graph_db.has_node(&stray().to_string()).await.unwrap());
            assert!(store.has_point("Entity", stray()));
            store
        }

        /// The dataset, its document, the document's two ledgered nodes with
        /// their `is_a` edge and their `name` points.
        async fn seed_dataset(&self) {
            let dataset = Dataset::new("ds".into(), self.owner_id, None, self.dataset_id);
            ops::datasets::create_dataset(&self.db, dataset)
                .await
                .unwrap();
            let location = self.storage.store(b"Paris:City", "ds.txt").await.unwrap();
            let data_id = Uuid::new_v4();
            let data = Data::builder(
                data_id,
                "ds.txt",
                &location,
                "file://ds.txt",
                "txt",
                "text/plain",
                "hash-paris",
                self.owner_id,
            )
            .build();
            ops::data::create_data(&self.db, data).await.unwrap();
            ops::datasets::attach_data_to_dataset(&self.db, self.dataset_id, data_id)
                .await
                .unwrap();

            self.add_node(paris(), "Entity", "Paris").await;
            self.add_node(city(), "EntityType", "city").await;
            self.graph_db
                .add_edge(&paris().to_string(), &city().to_string(), "is_a", None)
                .await
                .unwrap();
            let rows: Vec<GraphNode> = [(paris(), "Entity"), (city(), "EntityType")]
                .into_iter()
                .map(|(slug, node_type)| GraphNode {
                    id: Uuid::new_v4(),
                    slug,
                    user_id: self.owner_id,
                    data_id,
                    dataset_id: self.dataset_id,
                    pipeline_run_id: None,
                    label: None,
                    node_type: node_type.to_string(),
                    indexed_fields: json!(["name"]),
                    attributes: None,
                    created_at: chrono::Utc::now(),
                })
                .collect();
            ops::graph_storage::upsert_nodes(&self.db, &rows)
                .await
                .unwrap();
        }

        /// A graph node and its `name` vector point.
        async fn add_node(&self, id: Uuid, node_type: &str, name: &str) {
            self.graph_db
                .add_node_raw(json!({"id": id.to_string(), "type": node_type, "name": name}))
                .await
                .unwrap();
            let point = VectorPoint {
                id,
                vector: vec![0.5; 8],
                metadata: HashMap::from([("text".to_string(), json!(name))]),
            };
            self.vector_db
                .upsert_raw_vectors(node_type, "name", &[point])
                .await
                .unwrap();
        }

        fn has_point(&self, node_type: &str, id: Uuid) -> bool {
            self.vector_db.get_payload(node_type, "name", id).is_some()
        }

        async fn has_node(&self, id: Uuid) -> bool {
            self.graph_db.has_node(&id.to_string()).await.unwrap()
        }

        fn service(&self) -> DeleteService {
            DeleteService::new(
                self.storage.clone() as Arc<dyn StorageTrait>,
                self.db.clone() as Arc<dyn DeleteDb>,
            )
            .with_graph_db(self.graph_db.clone() as Arc<dyn GraphDBTrait>)
            .with_vector_db(self.vector_db.clone() as Arc<dyn VectorDB>)
        }

        fn manager(&self) -> DatasetManager {
            DatasetManager::new(self.db.clone() as Arc<dyn DatasetDb>)
        }

        /// The dataset and everything its ledger names are gone; the stray
        /// nodes, their edge and their points are untouched.
        async fn assert_soft_outcome(&self, case: &str) {
            let ingest: &dyn cognee::database::IngestDb = self.db.as_ref();
            assert!(
                ingest.get_dataset(self.dataset_id).await.unwrap().is_none(),
                "{case}: the dataset is deleted"
            );
            for (id, node_type) in [(paris(), "Entity"), (city(), "EntityType")] {
                assert!(!self.has_node(id).await, "{case}: {node_type} {id} goes");
                assert!(!self.has_point(node_type, id), "{case}: and its point");
            }
            for (id, node_type) in [(stray(), "Entity"), (thing(), "EntityType")] {
                assert!(
                    self.has_node(id).await,
                    "{case}: the unledgered degree-one {node_type} {id} stays"
                );
                assert!(self.has_point(node_type, id), "{case}: with its point");
            }
            let (_, edges) = self.graph_db.get_graph_data().await.unwrap();
            assert_eq!(edges.len(), 1, "{case}: only the stray is_a edge is left");
        }
    }

    /// Control: the same seed deleted hard sweeps the stray nodes, so the
    /// soft tests below would notice a sweep.
    #[tokio::test]
    async fn a_hard_dataset_delete_sweeps_the_unledgered_degree_one_node() {
        let store = Store::new().await;
        let result = store
            .service()
            .execute(&DeleteRequest {
                scope: DeleteScope::DatasetById {
                    dataset_id: store.dataset_id,
                },
                mode: DeleteMode::Hard,
                memory_only: false,
            })
            .await
            .unwrap();
        assert!(result.deleted_orphan_entities >= 1, "{result:?}");
        assert!(!store.has_node(stray()).await, "hard sweeps the stray node");
        assert!(!store.has_point("Entity", stray()), "with its point");
        assert!(!store.has_node(thing()).await, "and the stray EntityType");
    }

    #[tokio::test]
    async fn empty_dataset_leaves_an_unledgered_degree_one_node() {
        let store = Store::new().await;
        let result = store
            .manager()
            .empty_dataset(store.dataset_id, store.owner_id, None, &store.service())
            .await
            .unwrap();
        assert_eq!(result.deleted_datasets, 1);
        assert_eq!(result.deleted_orphan_entities, 0, "{result:?}");
        assert_eq!(result.deleted_orphan_entity_types, 0, "{result:?}");
        store.assert_soft_outcome("empty_dataset").await;
    }

    #[tokio::test]
    async fn delete_all_leaves_an_unledgered_degree_one_node() {
        let store = Store::new().await;
        let results = store
            .manager()
            .delete_all(store.owner_id, None, &store.service())
            .await
            .unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].deleted_orphan_entities, 0, "{:?}", results[0]);
        assert_eq!(
            results[0].deleted_orphan_entity_types, 0,
            "{:?}",
            results[0]
        );
        store.assert_soft_outcome("delete_all").await;
    }
}
