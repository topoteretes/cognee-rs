#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code — panics are acceptable failures"
)]
//! `prune_system` resets a Ladybug store lbug 0.12-0.14 wrote (SDK-1694 O12).
//!
//! Such a store (storage version 40 without the 0.15+ header marker) is
//! refused before the engine opens it, so nothing that needs the engines can
//! wipe it. Prune discards the graph anyway: it removes such a store first,
//! when no process has it open, and the next warm creates a fresh one. For
//! an embedded or mobile app this is the only way to reach a file in
//! app-private storage. A store some process has open keeps lbug's file
//! lock through a prune.
#![cfg(feature = "ladybug")]

use std::path::Path;
use std::sync::Arc;

use cognee::config::Settings;
use cognee_bindings_common::HandleState;
use cognee_bindings_common::ops::data::prune_system;

/// A hermetic handle with every store under `dir` (see `store_in_use.rs`).
fn handle_under(dir: &Path) -> Arc<HandleState> {
    handle_under_with(dir, false)
}

/// [`handle_under`], with `ENABLE_BACKEND_ACCESS_CONTROL` set as given.
fn handle_under_with(dir: &Path, access_control: bool) -> Arc<HandleState> {
    let settings = Settings {
        sections: [
            (
                "relational.url".to_string(),
                serde_json::json!(format!(
                    "sqlite://{}?mode=rwc",
                    dir.join("cognee.db").display()
                )),
            ),
            (
                "embedding.provider".to_string(),
                serde_json::json!("mock".to_owned()),
            ),
            (
                "llm.api_key".to_string(),
                serde_json::json!("sk-test".to_owned()),
            ),
        ]
        .into(),
        data_root_directory: dir.join("data").to_string_lossy().into_owned(),
        system_root_directory: dir.join("sys").to_string_lossy().into_owned(),
        enable_access_control: access_control,
        ..Settings::default()
    };
    Arc::new(HandleState::from_settings(settings))
}

#[tokio::test(flavor = "multi_thread")]
async fn prune_removes_a_refused_legacy_graph_store_and_the_next_warm_starts_fresh() {
    let dir = tempfile::tempdir().unwrap();
    let graph = dir.path().join("sys").join("graph");
    std::fs::create_dir_all(graph.parent().unwrap()).unwrap();
    std::fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../graph/tests/fixtures/ladybug/lbug-0.14.1-stale-catalog-tail.lbug"),
        &graph,
    )
    .unwrap();
    std::fs::write(dir.path().join("sys").join("graph.wal"), b"stale").unwrap();

    let handle = handle_under(dir.path());
    let err = match handle.services().await {
        Ok(_) => panic!("the version-40 store must be refused"),
        Err(e) => e,
    };
    assert!(
        err.detailed_message().contains("refused before opening"),
        "{}",
        err.detailed_message()
    );
    assert!(graph.exists(), "a refused open leaves the store in place");

    // Prune with the graph: the store and its sidecar go, and the engines
    // then build on a fresh store.
    let result = prune_system(&handle, &serde_json::json!({ "pruneGraph": true }))
        .await
        .expect("prune resets a refused store");
    assert_eq!(result["graphPruned"], serde_json::json!(true), "{result}");
    assert!(!dir.path().join("sys").join("graph.wal").exists());
    handle.close().await;
    assert_eq!(
        cognee::cognee_graph::read_store_storage_version(&graph),
        Some(cognee::cognee_graph::LBUG_STORAGE_VERSION),
        "the next open created a current store"
    );

    // Without the graph in the target, a refused store is left alone.
    std::fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../graph/tests/fixtures/ladybug/lbug-0.14.1-clean.lbug"),
        &graph,
    )
    .unwrap();
    let handle = handle_under(dir.path());
    assert!(
        prune_system(&handle, &serde_json::json!({ "pruneGraph": false }))
            .await
            .is_err(),
        "the engines still cannot be built"
    );
    assert_eq!(
        cognee::cognee_graph::read_store_storage_version(&graph),
        Some(40),
        "left alone"
    );
    handle.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_invalid_prune_call_deletes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let graph = dir.path().join("sys").join("graph");
    std::fs::create_dir_all(graph.parent().unwrap()).unwrap();
    std::fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../graph/tests/fixtures/ladybug/lbug-0.14.1-clean.lbug"),
        &graph,
    )
    .unwrap();

    // A closed handle fails its cheap checks before anything is removed.
    let handle = handle_under(dir.path());
    handle.close().await;
    let err = prune_system(&handle, &serde_json::json!({ "pruneGraph": true }))
        .await
        .expect_err("a closed handle cannot prune");
    assert!(err.to_string().contains("closed"), "{err}");
    assert!(graph.exists(), "nothing deleted");
}

#[cfg(unix)]
/// Env var naming the store `lock_probe_child` tries to open.
const LOCK_PROBE_PATH: &str = "COGNEE_TEST_PRUNE_LOCK_PROBE_PATH";

#[cfg(unix)]
/// Not a test of its own: the child process of [`probe_from_another_process`].
#[tokio::test]
#[ignore = "child process of probe_from_another_process"]
#[allow(
    clippy::disallowed_methods,
    reason = "test-only: the parent test passes the store path to its child process"
)]
async fn lock_probe_child() {
    let Ok(path) = std::env::var(LOCK_PROBE_PATH) else {
        return;
    };
    match cognee::graph::LadybugAdapter::new(&path).await {
        Ok(adapter) => {
            println!("PROBE:OPENED");
            cognee::graph::GraphDBTrait::close(&adapter).await.unwrap();
        }
        // The store's `.cognee-lock` (which refuses first) or lbug's lock.
        Err(e)
            if e.to_string().contains("Could not set lock")
                || e.to_string().contains("held by another process") =>
        {
            println!("PROBE:LOCKED_OUT")
        }
        Err(e) => println!("PROBE:OTHER {e}"),
    }
}

#[cfg(unix)]
/// Whether another process can open the store at `path`.
fn probe_from_another_process(path: &Path) -> String {
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "lock_probe_child", "--ignored", "--nocapture"])
        .env(LOCK_PROBE_PATH, path)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    stdout
        .lines()
        .find(|l| l.starts_with("PROBE:"))
        .unwrap_or_else(|| panic!("the probe printed nothing: {stdout}"))
        .to_string()
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn prune_on_a_warm_handle_keeps_the_graph_lock() {
    // The blocker this guards against: a header read on the open store
    // closed a descriptor and POSIX dropped lbug's fcntl lock, so a second
    // process could open the store after any prune.
    let dir = tempfile::tempdir().unwrap();
    let graph = dir.path().join("sys").join("graph");
    let handle = handle_under(dir.path());
    handle.services().await.expect("warm");
    assert_eq!(probe_from_another_process(&graph), "PROBE:LOCKED_OUT");

    let result = prune_system(&handle, &serde_json::json!({ "pruneGraph": true }))
        .await
        .unwrap();
    assert_eq!(result["graphPruned"], serde_json::json!(true), "{result}");
    assert_eq!(
        probe_from_another_process(&graph),
        "PROBE:LOCKED_OUT",
        "the store must stay locked after prune"
    );
    handle.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn under_per_dataset_storage_a_graph_only_prune_deletes_nothing() {
    // Per-dataset storage prunes a dataset's graph and vector together and
    // refuses one without the other; that refused call must not remove the
    // shared legacy store first.
    let dir = tempfile::tempdir().unwrap();
    let graph = dir.path().join("sys").join("graph");
    std::fs::create_dir_all(graph.parent().unwrap()).unwrap();
    std::fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../graph/tests/fixtures/ladybug/lbug-0.14.1-clean.lbug"),
        &graph,
    )
    .unwrap();
    let before = std::fs::read(&graph).unwrap();

    let handle = handle_under_with(dir.path(), true);
    let result = prune_system(
        &handle,
        &serde_json::json!({ "pruneGraph": true, "pruneVector": false }),
    )
    .await;
    assert!(result.is_err(), "the call is refused: {result:?}");
    assert_eq!(std::fs::read(&graph).unwrap(), before, "nothing deleted");
    handle.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn under_per_dataset_storage_a_prune_leaves_the_shared_store_alone() {
    // Per-dataset storage prunes each dataset's own stores; the shared
    // `<system root>/graph` is not part of that, so a valid graph-and-vector
    // prune must not delete it either.
    let dir = tempfile::tempdir().unwrap();
    let graph = dir.path().join("sys").join("graph");
    std::fs::create_dir_all(graph.parent().unwrap()).unwrap();
    std::fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../graph/tests/fixtures/ladybug/lbug-0.14.1-clean.lbug"),
        &graph,
    )
    .unwrap();
    let wal = dir.path().join("sys").join("graph.wal");
    std::fs::write(&wal, b"stale").unwrap();
    let before = std::fs::read(&graph).unwrap();

    let handle = handle_under_with(dir.path(), true);
    let result = prune_system(
        &handle,
        &serde_json::json!({ "pruneGraph": true, "pruneVector": true }),
    )
    .await
    .expect("a graph-and-vector prune is valid under per-dataset storage");
    assert_eq!(result["graphPruned"], serde_json::json!(true), "{result}");
    assert_eq!(
        std::fs::read(&graph).unwrap(),
        before,
        "the shared store is not touched"
    );
    assert!(wal.exists(), "nor its sidecars");
    handle.close().await;
}
