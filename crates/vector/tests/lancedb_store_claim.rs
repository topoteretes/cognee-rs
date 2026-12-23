#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "integration test — panics are acceptable"
)]
//! One live `LanceDbAdapter` per store directory, in this process and across
//! processes (`cognee_utils::store_claim`).
//!
//! Two LanceDB adapters on one directory keep separate write paths, so a
//! dataset-membership union one makes can be lost to the other's. The adapter
//! claims the directory before it creates or opens anything; a second open
//! fails with `VectorDBError::StoreInUse`, logged, and leaves the files alone.
#![cfg(all(feature = "lancedb", not(target_os = "android")))]

use std::path::Path;

use cognee_test_utils::child_process;
use cognee_utils::InUseReason;
use cognee_vector::{LanceDbAdapter, VectorDB, VectorDBError, VectorPoint};
use uuid::Uuid;

async fn seeded(path: &Path) -> (LanceDbAdapter, Uuid) {
    let adapter = LanceDbAdapter::new(path.to_path_buf()).await.unwrap();
    adapter.create_collection("Chunk", "text", 2).await.unwrap();
    let id = Uuid::new_v4();
    adapter
        .index_points("Chunk", "text", &[VectorPoint::new(id, vec![1.0, 0.0])])
        .await
        .unwrap();
    (adapter, id)
}

/// (That the refusal is logged is checked in a child process, which has a log
/// subscriber of its own: `a_second_process_is_refused_by_the_lock_file`.)
#[tokio::test]
async fn a_second_adapter_on_one_directory_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store.lance");
    let (first, id) = seeded(&path).await;
    assert_eq!(
        first.store_paths(),
        vec![cognee_utils::store_claim::store_key(&path)]
    );

    let Err(VectorDBError::StoreInUse(in_use)) = LanceDbAdapter::new(path.clone()).await else {
        panic!("a second adapter on the same directory must be refused");
    };
    assert_eq!(in_use.reason(), InUseReason::OpenInThisProcess);
    assert_eq!(in_use.store(), "lancedb vector");
    assert_eq!(in_use.path(), cognee_utils::store_claim::store_key(&path));
    let message = VectorDBError::StoreInUse(in_use).to_string();
    assert!(
        message.starts_with(cognee_utils::STORE_IN_USE_CODE),
        "{message}"
    );
    assert!(
        message.contains("already open in this process"),
        "{message}"
    );

    // The refusal touched nothing: the first still serves its row.
    let hits = first
        .search_similar("Chunk", "text", &[1.0, 0.0], 1)
        .await
        .unwrap();
    assert_eq!(hits[0].id, id);
}

/// A refused open creates nothing: the directory a claim holds before it
/// exists stays absent.
#[tokio::test]
async fn a_refused_open_creates_no_directory() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("nested").join("store.lance");
    let _held = cognee_utils::StoreClaim::acquire(&path, "lancedb vector").unwrap();
    assert!(matches!(
        LanceDbAdapter::new(path.clone()).await,
        Err(VectorDBError::StoreInUse(_))
    ));
    assert!(!path.exists(), "the refused open created the store");
}

/// `close` lets go of the directory: the closed adapter fails its next call
/// instead of writing on, reports no store, and a new adapter opens the
/// directory (with the data) without a retry.
#[tokio::test]
async fn a_closed_store_can_be_opened_again() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store.lance");
    let (first, id) = seeded(&path).await;
    first.close().await.unwrap();
    first.close().await.expect("idempotent");
    assert!(first.store_paths().is_empty());
    let error = first
        .search_similar("Chunk", "text", &[1.0, 0.0], 1)
        .await
        .expect_err("a closed adapter serves no more");
    assert!(error.to_string().contains("closed"), "{error}");

    // `first` is still alive (closed, not dropped).
    let second = LanceDbAdapter::new(path.clone()).await.unwrap();
    let hits = second
        .search_similar("Chunk", "text", &[1.0, 0.0], 1)
        .await
        .unwrap();
    assert_eq!(hits[0].id, id);
    drop(first);
}

#[tokio::test]
async fn a_dropped_store_can_be_opened_again() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store.lance");
    let (first, _) = seeded(&path).await;
    drop(first);
    LanceDbAdapter::new(path).await.unwrap();
}

// That a reopen right after close() waits for the closed adapter's
// in-flight calls is pinned deterministically by the adapter's unit test
// `a_reopen_waits_for_an_operation_the_closed_adapter_still_runs`.

/// `memory://` is not a local directory: nothing to claim.
#[tokio::test]
async fn a_memory_uri_is_never_claimed() {
    let a = LanceDbAdapter::new("memory://claims".into()).await.unwrap();
    let b = LanceDbAdapter::new("memory://claims".into()).await.unwrap();
    assert!(a.store_paths().is_empty());
    assert!(b.store_paths().is_empty());
}

const CHILD_STORE_PATH: &str = "COGNEE_TEST_LANCEDB_CHILD_STORE";

/// The child half of [`a_second_process_is_refused_by_the_lock_file`]: opens
/// the store the parent names and prints how that went.
#[tokio::test]
#[ignore = "run by a_second_process_is_refused_by_the_lock_file in a child process"]
#[allow(
    clippy::disallowed_methods,
    reason = "test-only: the parent test passes the store path to its child process"
)]
async fn cross_process_open_child() {
    let Ok(path) = std::env::var(CHILD_STORE_PATH) else {
        return;
    };
    // This process's own subscriber: the refusals below must be logged.
    child_process::init_child_log();
    match LanceDbAdapter::new(path.clone().into()).await {
        Ok(adapter) => {
            let rows = adapter.collection_size("Chunk", "text").await.unwrap();
            println!("CHILD:OPENED {rows}");
        }
        Err(VectorDBError::StoreInUse(in_use))
            if in_use.reason() == InUseReason::HeldByAnotherProcess =>
        {
            println!("CHILD:REFUSED {in_use}");
        }
        Err(other) => println!("CHILD:OTHER {other}"),
    }
    // And a second open within this process, refused and logged too.
    let local = std::path::PathBuf::from(format!("{path}-child-local"));
    let _first = LanceDbAdapter::new(local.clone()).await.unwrap();
    assert!(matches!(
        LanceDbAdapter::new(local).await,
        Err(VectorDBError::StoreInUse(_))
    ));
}

/// Run [`cross_process_open_child`] in a child process on `path`: its
/// `CHILD:` line and everything it printed (its log included).
fn open_from_another_process(path: &Path) -> (String, String) {
    child_process::run_ignored_test(
        "cross_process_open_child",
        (CHILD_STORE_PATH, path.as_os_str()),
    )
}

/// Another process cannot open a directory this one holds: the lock file
/// refuses it with STORE_IN_USE, naming this process; once closed here, it
/// opens there.
#[tokio::test]
async fn a_second_process_is_refused_by_the_lock_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store.lance");
    let (first, _) = seeded(&path).await;

    let (refused, output) = open_from_another_process(&path);
    assert!(refused.starts_with("CHILD:REFUSED"), "{refused}");
    // Both refusals were logged at warn where they were raised, once each.
    for reason in ["held by another process", "already open in this process"] {
        let lines = child_process::warn_lines(&output, &["lancedb vector", reason]);
        assert_eq!(lines.len(), 1, "one warning for {reason:?}: {output}");
    }
    assert!(refused.contains("held by another process"), "{refused}");
    // (Unix: a Windows lock hides the pid the lock file names.)
    if cfg!(unix) {
        assert!(
            refused.contains(&format!("pid {}", std::process::id())),
            "{refused}"
        );
    }

    first.close().await.unwrap();
    drop(first);
    assert_eq!(open_from_another_process(&path).0, "CHILD:OPENED 1");
}
