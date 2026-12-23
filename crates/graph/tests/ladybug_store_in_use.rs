#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code — panics are acceptable failures"
)]
//! The in-process guard against two live `LadybugAdapter`s on one file.
//!
//! lbug's file lock is a process-owned POSIX record lock, so it never refuses
//! a second `Database` on a path this process already has open, and two
//! instances on one file destroy each other's writes
//! (`tests/ladybug_stale_instance.rs`). The adapter claims the path in a
//! process-wide registry before it opens anything, so the second open fails
//! loudly with `GraphDBError::StoreInUse` instead.
#![cfg(feature = "ladybug")]

use cognee_graph::{GraphDBError, GraphDBTrait, LadybugAdapter};
use cognee_utils::STORE_IN_USE_CODE;

#[tokio::test]
async fn a_second_live_open_of_one_graph_is_refused_naming_the_path() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("graph");
    let first = LadybugAdapter::new(db.to_str().unwrap()).await.unwrap();
    first.initialize().await.unwrap();

    let Err(GraphDBError::StoreInUse(in_use)) = LadybugAdapter::new(db.to_str().unwrap()).await
    else {
        panic!("a second live open of the same graph must be refused");
    };
    // The canonical key (case-folded on a case-insensitive filesystem).
    assert_eq!(in_use.path(), cognee_utils::store_claim::store_key(&db));
    let message = GraphDBError::StoreInUse(in_use).to_string();
    assert!(message.starts_with(STORE_IN_USE_CODE), "{message}");

    // The refused open touched nothing: the first adapter still serves.
    first.get_graph_data().await.unwrap();
    first.close().await.unwrap();
}

#[tokio::test]
async fn a_closed_graph_can_be_opened_again() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("graph");
    let first = LadybugAdapter::new(db.to_str().unwrap()).await.unwrap();
    first.initialize().await.unwrap();
    first.close().await.unwrap();

    // `first` is still alive (closed, not dropped): the claim follows the
    // database, not the adapter.
    let second = LadybugAdapter::new(db.to_str().unwrap()).await.unwrap();
    second.initialize().await.unwrap();
    second.close().await.unwrap();
    drop(first);
}

#[tokio::test]
async fn a_dropped_graph_can_be_opened_again() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("graph");
    let first = LadybugAdapter::new(db.to_str().unwrap()).await.unwrap();
    first.initialize().await.unwrap();
    drop(first);

    let second = LadybugAdapter::new(db.to_str().unwrap()).await.unwrap();
    second.initialize().await.unwrap();
    second.close().await.unwrap();
}

#[tokio::test]
async fn different_graphs_open_side_by_side() {
    let dir = tempfile::tempdir().unwrap();
    let a = LadybugAdapter::new(dir.path().join("a").to_str().unwrap())
        .await
        .unwrap();
    let b = LadybugAdapter::new(dir.path().join("b").to_str().unwrap())
        .await
        .unwrap();
    a.initialize().await.unwrap();
    b.initialize().await.unwrap();
    a.close().await.unwrap();
    b.close().await.unwrap();
}

#[tokio::test]
async fn in_memory_graphs_are_never_claimed() {
    let a = LadybugAdapter::new(":memory:").await.unwrap();
    let b = LadybugAdapter::new(":memory:").await.unwrap();
    a.initialize().await.unwrap();
    b.initialize().await.unwrap();
}

/// A refused open creates no file: the store a claim holds before it exists
/// stays absent. (That it is logged is checked in a child process, which has
/// a log subscriber of its own: `a_second_process_is_refused_by_the_lock_file`.)
#[tokio::test]
async fn a_refused_open_touches_no_file() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("graph");
    let _held = cognee_utils::StoreClaim::acquire(&db, "ladybug graph").unwrap();

    let Err(GraphDBError::StoreInUse(in_use)) = LadybugAdapter::new(db.to_str().unwrap()).await
    else {
        panic!("a held store must be refused");
    };
    assert_eq!(
        in_use.reason(),
        cognee_utils::InUseReason::OpenInThisProcess
    );
    assert!(
        in_use.to_string().contains("already open in this process"),
        "{in_use}"
    );
    assert!(!db.exists(), "the refused open created the store");
    for suffix in cognee_graph::LADYBUG_SIDECAR_SUFFIXES {
        assert!(!dir.path().join(format!("graph{suffix}")).exists());
    }
}

/// Close, then open again at once, while other tasks keep querying the old
/// adapter: the reopen never fails for a query still finishing on the closed
/// engine (it waits for the claim's release instead), and needs no retry.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_reopen_right_after_close_waits_for_in_flight_queries() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("graph");
    for _ in 0..5 {
        let first = std::sync::Arc::new(LadybugAdapter::new(db.to_str().unwrap()).await.unwrap());
        first.initialize().await.unwrap();
        let readers: Vec<_> = (0..2)
            .map(|_| {
                let adapter = std::sync::Arc::clone(&first);
                tokio::spawn(async move {
                    // Until the close reaches this clone. Queries run inline
                    // on the worker, so yield between them: the test's own
                    // task needs a worker too.
                    while adapter.get_graph_data().await.is_ok() {
                        tokio::task::yield_now().await;
                    }
                })
            })
            .collect();
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        first.close().await.unwrap();
        let second = LadybugAdapter::new(db.to_str().unwrap())
            .await
            .expect("the reopen waits for the closed engine's in-flight queries");
        second.initialize().await.unwrap();
        second.close().await.unwrap();
        for reader in readers {
            reader.await.unwrap();
        }
    }
}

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
    match LadybugAdapter::new(&path).await {
        Ok(adapter) => {
            println!("CHILD:OPENED");
            adapter.close().await.unwrap();
        }
        Err(GraphDBError::StoreInUse(in_use))
            if in_use.reason() == cognee_utils::InUseReason::HeldByAnotherProcess =>
        {
            println!("CHILD:REFUSED {in_use}");
        }
        Err(other) => println!("CHILD:OTHER {other}"),
    }
    // And a second open within this process, refused and logged too.
    let local = format!("{path}-child-local");
    let first = LadybugAdapter::new(&local).await.unwrap();
    assert!(matches!(
        LadybugAdapter::new(&local).await,
        Err(GraphDBError::StoreInUse(_))
    ));
    first.close().await.unwrap();
}

const CHILD_STORE_PATH: &str = "COGNEE_TEST_LADYBUG_CHILD_STORE";

/// Run [`cross_process_open_child`] in a child process on `path`: its
/// `CHILD:` line and everything it printed (its log included).
fn open_from_another_process(path: &std::path::Path) -> (String, String) {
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

/// Another process cannot open a store this one holds: the lock file refuses
/// it with STORE_IN_USE (not lbug's own lock error), naming this process;
/// once closed here, it opens there.
#[tokio::test]
async fn a_second_process_is_refused_by_the_lock_file() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("graph");
    let first = LadybugAdapter::new(db.to_str().unwrap()).await.unwrap();
    first.initialize().await.unwrap();

    let (refused, output) = open_from_another_process(&db);
    assert!(refused.starts_with("CHILD:REFUSED"), "{refused}");
    // Both refusals were logged at warn where they were raised.
    for reason in ["held by another process", "already open in this process"] {
        assert!(
            output
                .lines()
                .any(|l| l.contains("WARN") && l.contains("ladybug graph") && l.contains(reason)),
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
    first.get_graph_data().await.expect("ours still serves");

    first.close().await.unwrap();
    drop(first);
    assert_eq!(open_from_another_process(&db).0, "CHILD:OPENED");
}
