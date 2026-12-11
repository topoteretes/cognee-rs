#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::disallowed_methods,
    reason = "test code; the test points $HOME at a scratch dir to scope `~`"
)]
//! A Ladybug store path with a leading `~` (SDK-1694 O12).
//!
//! lbug expands a leading `~` to the home directory itself. The adapter must
//! expand it first, the same way, so the store claim, the header the open
//! error reads and the engine all see the same file. Its own test binary,
//! because it changes `$HOME` for the whole process.
#![cfg(all(feature = "ladybug", unix))]

use std::path::Path;

use cognee_graph::{
    GraphDBError, LBUG_STORAGE_VERSION, LadybugAdapter, read_store_storage_version,
    remove_legacy_store, resolve_store_path,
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

    // A store the engine cannot read under `~`: the error explains it from
    // the header of the real file, and names it. The residual lbug 0.14 case
    // (stale catalog tail, header byte 44 = 0x02) is one.
    let store = home.path().join("tilde-graph");
    let mut bytes = std::fs::read(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/ladybug/lbug-0.14.1-stale-catalog-tail.lbug"),
    )
    .unwrap();
    bytes[44] = 0x02;
    std::fs::write(&store, &bytes).unwrap();
    let err = match LadybugAdapter::new("~/tilde-graph").await {
        Ok(_) => panic!("the residual lbug 0.14 store must not open"),
        Err(e) => e,
    };
    let GraphDBError::InitializationError(message) = &err else {
        panic!("expected InitializationError, got {err:?}");
    };
    assert!(
        message.contains("with the lbug 0.15+ header marker"),
        "{message}"
    );
    assert!(message.contains(store.to_str().unwrap()), "{message}");
    assert_eq!(std::fs::read(&store).unwrap(), bytes, "untouched");

    // One claim for one store, whichever spelling opens it.
    std::fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/ladybug/lbug-0.14.1-clean.lbug"),
        &store,
    )
    .unwrap();
    let adapter = LadybugAdapter::new("~/tilde-graph").await.unwrap();
    assert!(matches!(
        LadybugAdapter::new(store.to_str().unwrap()).await,
        Err(GraphDBError::StoreInUse(_))
    ));
    adapter.close().await.unwrap();
    assert_eq!(
        read_store_storage_version(&store),
        Some(LBUG_STORAGE_VERSION),
        "the engine opened the file under $HOME"
    );

    // remove_legacy_store resolves `~` the same way: a store refused for its
    // pending lbug 0.14 WAL under `~` is removed, with its WAL.
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/ladybug");
    std::fs::copy(fixtures.join("lbug-0.14.1-pending-wal.lbug"), &store).unwrap();
    let wal = home.path().join("tilde-graph.wal");
    std::fs::copy(fixtures.join("lbug-0.14.1-pending-wal.lbug.wal"), &wal).unwrap();
    assert!(remove_legacy_store("~/tilde-graph").unwrap());
    assert!(!store.exists(), "the store under $HOME is gone");
    assert!(!wal.exists(), "its WAL is gone");
}
