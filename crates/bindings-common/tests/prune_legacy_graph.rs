#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code — panics are acceptable failures"
)]
//! `prune_system` resets a Ladybug store the adapter refuses to open
//! (SDK-1694 O12).
//!
//! A store with storage version 40 is refused before the engine opens it, so
//! nothing that needs the engines can wipe it. Prune discards the graph
//! anyway: it removes such a store first, and the next warm creates a fresh
//! one. For an embedded or mobile app this is the only way to reach a file in
//! app-private storage.
#![cfg(feature = "ladybug")]

use std::path::Path;
use std::sync::Arc;

use cognee::config::Settings;
use cognee_bindings_common::HandleState;
use cognee_bindings_common::ops::data::prune_system;

/// A hermetic handle with every store under `dir` (see `store_in_use.rs`).
fn handle_under(dir: &Path) -> Arc<HandleState> {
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
