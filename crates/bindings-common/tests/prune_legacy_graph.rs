#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code — panics are acceptable failures"
)]
//! `prune_system` with the graph on a Ladybug store lbug 0.12-0.14 wrote
//! (SDK-1694 O12, F5).
//!
//! Earlier builds refused such a store (storage version 40 without the 0.15+
//! header marker) before the engine opened it, so prune removed it first,
//! without opening it. The linked engine now opens and upgrades it in place
//! (SDK-1694 F5), so prune wipes it through the engine like any other store.
//! The one version-40 store still refused is one next to a WAL lbug
//! 0.12-0.17 wrote, whose commits the engine would drop: prune removes that one first, as
//! before. A store some process has open keeps lbug's file lock through a
//! prune, and an invalid or per-dataset prune does not touch the shared
//! store.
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
async fn prune_wipes_an_lbug_014_store_through_the_engine() {
    let dir = tempfile::tempdir().unwrap();
    let graph = dir.path().join("sys").join("graph");
    std::fs::create_dir_all(graph.parent().unwrap()).unwrap();
    // The stale-tail store: the one lbug 0.23 failed to open.
    std::fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../graph/tests/fixtures/ladybug/lbug-0.14.1-stale-catalog-tail.lbug"),
        &graph,
    )
    .unwrap();
    assert_eq!(
        cognee::cognee_graph::read_store_storage_version(&graph),
        Some(40)
    );

    // The engines build on it: the store is opened, not refused.
    let handle = handle_under(dir.path());
    handle
        .services()
        .await
        .unwrap_or_else(|e| panic!("an lbug 0.14 store opens: {}", e.detailed_message()));

    let result = prune_system(&handle, &serde_json::json!({ "pruneGraph": true }))
        .await
        .expect("prune wipes the store through the engine");
    assert_eq!(result["graphPruned"], serde_json::json!(true), "{result}");
    assert!(graph.exists(), "wiped through the engine, not deleted");
    handle.close().await;
    assert_eq!(
        cognee::cognee_graph::read_store_storage_version(&graph),
        Some(cognee::cognee_graph::LBUG_STORAGE_VERSION),
        "upgraded in place"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn prune_removes_a_store_refused_for_its_pending_wal_and_the_next_warm_starts_fresh() {
    let dir = tempfile::tempdir().unwrap();
    let graph = dir.path().join("sys").join("graph");
    let wal = dir.path().join("sys").join("graph.wal");
    std::fs::create_dir_all(graph.parent().unwrap()).unwrap();
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("../graph/tests/fixtures/ladybug");
    std::fs::copy(fixtures.join("lbug-0.14.1-pending-wal.lbug"), &graph).unwrap();
    std::fs::copy(fixtures.join("lbug-0.14.1-pending-wal.lbug.wal"), &wal).unwrap();

    let handle = handle_under(dir.path());
    let err = match handle.services().await {
        Ok(_) => panic!("a version-40 store with a pending WAL must be refused"),
        Err(e) => e,
    };
    assert!(
        err.detailed_message()
            .contains("cannot replay a WAL in that format"),
        "{}",
        err.detailed_message()
    );
    assert!(graph.exists() && wal.exists(), "a refused open leaves both");

    // Prune with the graph: the store and its WAL go, and the engines then
    // build on a fresh store.
    let result = prune_system(&handle, &serde_json::json!({ "pruneGraph": true }))
        .await
        .expect("prune resets a refused store");
    assert_eq!(result["graphPruned"], serde_json::json!(true), "{result}");
    assert!(!wal.exists());
    handle.close().await;
    assert_eq!(
        cognee::cognee_graph::read_store_storage_version(&graph),
        Some(cognee::cognee_graph::LBUG_STORAGE_VERSION),
        "the next open created a current store"
    );

    // Without the graph in the target, a refused store is left alone.
    std::fs::copy(fixtures.join("lbug-0.14.1-pending-wal.lbug"), &graph).unwrap();
    std::fs::copy(fixtures.join("lbug-0.14.1-pending-wal.lbug.wal"), &wal).unwrap();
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
    assert!(wal.exists(), "with its WAL");
    handle.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_invalid_prune_call_deletes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let graph = dir.path().join("sys").join("graph");
    let wal = dir.path().join("sys").join("graph.wal");
    std::fs::create_dir_all(graph.parent().unwrap()).unwrap();
    // A store prune would remove, if the call were valid.
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("../graph/tests/fixtures/ladybug");
    std::fs::copy(fixtures.join("lbug-0.14.1-pending-wal.lbug"), &graph).unwrap();
    std::fs::copy(fixtures.join("lbug-0.14.1-pending-wal.lbug.wal"), &wal).unwrap();

    // A closed handle fails its cheap checks before anything is touched.
    let handle = handle_under(dir.path());
    handle.close().await;
    let err = prune_system(&handle, &serde_json::json!({ "pruneGraph": true }))
        .await
        .expect_err("a closed handle cannot prune");
    assert!(err.to_string().contains("closed"), "{err}");
    assert!(graph.exists() && wal.exists(), "nothing deleted");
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
        Err(e) if e.to_string().contains("Could not set lock") => println!("PROBE:LOCKED_OUT"),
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
    // refuses one without the other; that refused call must not touch the
    // shared store.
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
