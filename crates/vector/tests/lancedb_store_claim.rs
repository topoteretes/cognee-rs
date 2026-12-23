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
use std::sync::Arc;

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

#[tokio::test]
/// (That the refusal is logged is checked in a child process, which has a log
/// subscriber of its own: `a_second_process_is_refused_by_the_lock_file`.)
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

/// Close, then open again at once, while other tasks keep searching the old
/// adapter: the reopen waits for their in-flight calls instead of failing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_reopen_right_after_close_waits_for_in_flight_calls() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store.lance");
    for _ in 0..3 {
        let (first, _) = seeded(&path).await;
        let first = Arc::new(first);
        let readers: Vec<_> = (0..2)
            .map(|_| {
                let adapter = Arc::clone(&first);
                tokio::spawn(async move {
                    while adapter
                        .search_similar("Chunk", "text", &[1.0, 0.0], 1)
                        .await
                        .is_ok()
                    {
                        tokio::task::yield_now().await;
                    }
                })
            })
            .collect();
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        first.close().await.unwrap();
        let second = LanceDbAdapter::new(path.clone())
            .await
            .expect("the reopen waits for the closed adapter's in-flight calls");
        drop(second);
        for reader in readers {
            reader.await.unwrap();
        }
    }
}

/// An object-store URI is not a local directory: nothing to claim.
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
    tracing_subscriber::fmt()
        .with_writer(std::io::stdout)
        .with_ansi(false)
        .with_max_level(tracing::Level::WARN)
        .init();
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
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "cross_process_open_child",
            "--ignored",
            "--nocapture",
        ])
        .env(CHILD_STORE_PATH, path)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(out.status.success(), "the child failed: {stdout}");
    let line = stdout
        .lines()
        .find(|l| l.starts_with("CHILD:"))
        .unwrap_or_else(|| panic!("the child printed nothing: {stdout}"))
        .to_string();
    (line, stdout)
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
    // Both refusals were logged at warn where they were raised.
    for reason in ["held by another process", "already open in this process"] {
        assert!(
            output
                .lines()
                .any(|l| l.contains("WARN") && l.contains("lancedb vector") && l.contains(reason)),
            "no warning for {reason:?}: {output}"
        );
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
