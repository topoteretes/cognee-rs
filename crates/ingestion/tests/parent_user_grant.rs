#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code — panics are acceptable failures"
)]
//! SDK-1883: a dataset `add` creates for an agent/service caller is granted to
//! the caller's parent user too, as Python's `load_or_create_datasets` →
//! `create_authorized_dataset` does (`user.parent_user_id`).
//!
//! [`AddPipeline::with_parent_user`] wires the parent; the grant follows the
//! owner's rules: only a dataset this pipeline creates, only with an ACL, and
//! nothing more when the parent is the owner.

use std::sync::Arc;

use cognee_core::RayonThreadPool;
use cognee_database::{AclDb, IngestDb, connect, initialize};
use cognee_graph::MockGraphDB;
use cognee_ingestion::{AddParams, AddPipeline, generate_dataset_id};
use cognee_models::{DataInput, Dataset};
use cognee_storage::{LocalStorage, StorageTrait};
use cognee_test_utils::MockAclDb;
use cognee_vector::MockVectorDB;
use tempfile::TempDir;
use uuid::Uuid;

const PERMISSIONS: [&str; 4] = ["read", "write", "delete", "share"];

async fn make_pipeline(dir: &TempDir) -> (AddPipeline, Arc<cognee_database::DatabaseConnection>) {
    let db_path = dir.path().join("cognee.db");
    std::fs::File::create(&db_path).expect("sqlite db file should be created");
    let db = connect(&format!("sqlite://{}", db_path.display()))
        .await
        .expect("connect");
    initialize(&db).await.expect("initialize");
    let db = Arc::new(db);

    let storage = Arc::new(LocalStorage::new(dir.path().join("storage")));
    storage.initialize().await.expect("storage.initialize");

    let pipeline = AddPipeline::new(
        storage as Arc<dyn StorageTrait>,
        Arc::clone(&db) as Arc<dyn IngestDb>,
    )
    .with_thread_pool(Arc::new(RayonThreadPool::with_default_threads().unwrap()))
    .with_graph_db(Arc::new(MockGraphDB::new()))
    .with_vector_db(Arc::new(MockVectorDB::new()))
    .with_database(db.clone());

    (pipeline, db)
}

fn has_all(acl: &MockAclDb, principal: Uuid, dataset: Uuid) -> bool {
    PERMISSIONS
        .iter()
        .all(|p| acl.has_grant(principal, dataset, p))
}

fn has_any(acl: &MockAclDb, principal: Uuid, dataset: Uuid) -> bool {
    PERMISSIONS
        .iter()
        .any(|p| acl.has_grant(principal, dataset, p))
}

async fn add_text(pipeline: &AddPipeline, dataset: &str, owner: Uuid) {
    pipeline
        .add(
            vec![DataInput::Text(format!("a note for {dataset}"))],
            dataset,
            owner,
            None,
        )
        .await
        .expect("add");
}

/// Scenario: an agent caller (parent set) adds into a dataset name it has
/// not used yet.
/// Expected: the dataset is created, and both the owner and the parent hold
/// all four permissions on it.
#[tokio::test(flavor = "multi_thread")]
async fn a_created_dataset_is_granted_to_the_parent_user() {
    let dir = TempDir::new().expect("tempdir");
    let (pipeline, _db) = make_pipeline(&dir).await;
    let (owner, parent) = (Uuid::new_v4(), Uuid::new_v4());
    let acl = Arc::new(MockAclDb::new());
    let pipeline = pipeline
        .with_acl_db(Arc::clone(&acl) as Arc<dyn AclDb>)
        .with_parent_user(Some(parent));
    assert_eq!(pipeline.parent_user(), Some(parent));

    add_text(&pipeline, "agent_ds", owner).await;

    let id = generate_dataset_id("agent_ds", owner, None);
    assert!(has_all(&acl, owner, id), "the owner is granted");
    assert!(has_all(&acl, parent, id), "the parent is granted too");
}

/// Scenario: the agent adds into a dataset that already exists (created
/// before, without a parent).
/// Expected: the existing dataset's ACL is left untouched — the parent gets
/// nothing, as in Python, which grants only on create.
#[tokio::test(flavor = "multi_thread")]
async fn an_existing_dataset_is_not_granted_to_the_parent() {
    let dir = TempDir::new().expect("tempdir");
    let (pipeline, db) = make_pipeline(&dir).await;
    let (owner, parent) = (Uuid::new_v4(), Uuid::new_v4());
    let id = generate_dataset_id("existing_ds", owner, None);
    db.create_dataset(Dataset::new("existing_ds".into(), owner, None, id))
        .await
        .expect("seed the dataset");
    let acl = Arc::new(MockAclDb::new());
    let pipeline = pipeline
        .with_acl_db(Arc::clone(&acl) as Arc<dyn AclDb>)
        .with_parent_user(Some(parent));

    add_text(&pipeline, "existing_ds", owner).await;

    assert!(
        !has_any(&acl, parent, id),
        "an existing dataset is not shared"
    );
    assert_eq!(acl.grant_count(), 0, "nothing is granted at all");
}

/// Scenario: the agent adds by dataset id.
/// Expected: the by-id path creates nothing and grants nothing, the parent
/// included.
#[tokio::test(flavor = "multi_thread")]
async fn the_by_id_path_does_not_grant_the_parent() {
    let dir = TempDir::new().expect("tempdir");
    let (pipeline, db) = make_pipeline(&dir).await;
    let (owner, parent) = (Uuid::new_v4(), Uuid::new_v4());
    let id = generate_dataset_id("by_id_ds", owner, None);
    db.create_dataset(Dataset::new("by_id_ds".into(), owner, None, id))
        .await
        .expect("seed the dataset");
    let acl = Arc::new(MockAclDb::new());
    let pipeline = pipeline
        .with_acl_db(Arc::clone(&acl) as Arc<dyn AclDb>)
        .with_parent_user(Some(parent));

    pipeline
        .add_with_params(
            vec![DataInput::Text("by id".into())],
            "by_id_ds",
            owner,
            None,
            &AddParams {
                dataset_id: Some(id),
                ..AddParams::default()
            },
        )
        .await
        .expect("add by id");

    assert!(!has_any(&acl, parent, id));
    assert_eq!(acl.grant_count(), 0);
}

/// Scenario: the parent id equals the owner (a self-parented user).
/// Expected: the owner's four grants only — no duplicate principal or grant.
#[tokio::test(flavor = "multi_thread")]
async fn a_parent_equal_to_the_owner_adds_nothing() {
    let dir = TempDir::new().expect("tempdir");
    let (pipeline, _db) = make_pipeline(&dir).await;
    let owner = Uuid::new_v4();
    let acl = Arc::new(MockAclDb::new());
    let pipeline = pipeline
        .with_acl_db(Arc::clone(&acl) as Arc<dyn AclDb>)
        .with_parent_user(Some(owner));

    add_text(&pipeline, "self_ds", owner).await;

    let id = generate_dataset_id("self_ds", owner, None);
    assert!(has_all(&acl, owner, id));
    assert_eq!(acl.grant_count(), 4, "the owner's four grants only");
    assert_eq!(acl.principal_count(), 1);
}

/// Scenario: a parent is wired but no ACL.
/// Expected: the dataset is created and nothing is granted (there is nowhere
/// to grant), exactly as for the owner.
#[tokio::test(flavor = "multi_thread")]
async fn without_an_acl_nothing_is_granted() {
    let dir = TempDir::new().expect("tempdir");
    let (pipeline, db) = make_pipeline(&dir).await;
    let (owner, parent) = (Uuid::new_v4(), Uuid::new_v4());
    let pipeline = pipeline.with_parent_user(Some(parent));

    add_text(&pipeline, "no_acl_ds", owner).await;

    assert!(
        db.get_dataset_by_name_in_tenant("no_acl_ds", owner, None)
            .await
            .expect("lookup")
            .is_some(),
        "the dataset is still created"
    );
}

/// Scenario: the parent's grant fails after the owner's succeeded.
/// Expected: the `add` fails (as a failed owner grant does), so the caller
/// learns the dataset is not shared, rather than a silent success.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_parent_grant_fails_the_add() {
    let dir = TempDir::new().expect("tempdir");
    let (pipeline, _db) = make_pipeline(&dir).await;
    let (owner, parent) = (Uuid::new_v4(), Uuid::new_v4());
    let acl = Arc::new(MockAclDb::failing_grants_to(parent));
    let pipeline = pipeline
        .with_acl_db(Arc::clone(&acl) as Arc<dyn AclDb>)
        .with_parent_user(Some(parent));

    let err = pipeline
        .add(vec![DataInput::Text("x".into())], "fail_ds", owner, None)
        .await
        .expect_err("the parent grant failed");
    assert!(err.to_string().contains(&parent.to_string()), "{err}");
    let id = generate_dataset_id("fail_ds", owner, None);
    assert!(has_all(&acl, owner, id), "the owner was granted first");
    assert!(!has_any(&acl, parent, id));
}
