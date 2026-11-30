#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::disallowed_methods,
    reason = "test code; the test points $HOME at a scratch dir to scope `~`"
)]
//! A Ladybug store path with a leading `~` (SDK-1694 O12).
//!
//! lbug expands a leading `~` to the home directory itself. The adapter must
//! expand it first, the same way, so the store claim, the storage-version
//! check and the engine all see the same file; checking the literal path let
//! a version-40 store under `~` open unguarded. Its own test binary, because
//! it changes `$HOME` for the whole process.
#![cfg(all(feature = "ladybug", unix))]

use std::path::Path;

use cognee_graph::{
    GraphDBError, LBUG_STORAGE_VERSION, LadybugAdapter, LadybugOpenOptions,
    read_store_storage_version, remove_legacy_store, resolve_store_path,
};

#[tokio::test]
async fn a_tilde_path_is_checked_claimed_and_opened_as_one_file() {
    let home = tempfile::tempdir().unwrap();
    // SAFETY: the only test in this binary; nothing else reads the env.
    unsafe { std::env::set_var("HOME", home.path()) };
    let home_str = home.path().to_str().unwrap();

    assert_eq!(
        resolve_store_path("~/tilde-graph").unwrap(),
        format!("{home_str}/tilde-graph")
    );
    // lbug appends the rest verbatim, so `~g` expands too.
    assert_eq!(resolve_store_path("~g").unwrap(), format!("{home_str}g"));
    assert_eq!(resolve_store_path("/a/~b").unwrap(), "/a/~b");
    assert_eq!(resolve_store_path(":memory:").unwrap(), ":memory:");

    // A version-40 store under `~` is refused, naming the real file.
    let store = home.path().join("tilde-graph");
    std::fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/ladybug/lbug-0.14.1-clean.lbug"),
        &store,
    )
    .unwrap();
    let err = match LadybugAdapter::new("~/tilde-graph").await {
        Ok(_) => panic!("a version-40 store under `~` must be refused"),
        Err(e) => e,
    };
    let GraphDBError::InitializationError(message) = &err else {
        panic!("expected InitializationError, got {err:?}");
    };
    assert!(message.contains("refused before opening"), "{message}");
    assert!(message.contains(store.to_str().unwrap()), "{message}");
    assert_eq!(read_store_storage_version(&store), Some(40), "untouched");

    // One claim for one store, whichever spelling opens it.
    let unsafe_open = LadybugOpenOptions {
        allow_unsafe_legacy_store: true,
        ..LadybugOpenOptions::default()
    };
    let adapter = LadybugAdapter::with_options("~/tilde-graph", unsafe_open)
        .await
        .unwrap();
    assert!(matches!(
        LadybugAdapter::with_options(store.to_str().unwrap(), unsafe_open).await,
        Err(GraphDBError::StoreInUse(_))
    ));
    adapter.close().await.unwrap();
    assert_eq!(
        read_store_storage_version(&store),
        Some(LBUG_STORAGE_VERSION),
        "the engine opened the file under $HOME"
    );

    // remove_legacy_store resolves `~` the same way.
    std::fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/ladybug/lbug-0.14.1-clean.lbug"),
        &store,
    )
    .unwrap();
    assert!(remove_legacy_store("~/tilde-graph").unwrap());
    assert!(!store.exists());
}
