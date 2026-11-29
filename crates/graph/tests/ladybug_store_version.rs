#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code — panics are acceptable failures"
)]
//! Opening Ladybug stores written by lbug 0.14.1 with the linked lbug 0.23.0
//! (SDK-1694 O12).
//!
//! 0.23 accepts storage version 40, which 0.14 stamps, and upgrades such a
//! store in place. But 0.15+ also reads a catalog section (`graphs`) that 0.14
//! never wrote, without gating it on the storage version, so it parses
//! whatever bytes follow the 0.14 catalog in its last page. 0.14 does not zero
//! that tail: a store written by a fresh process has zeros there and opens; a
//! store written by a process whose memory had been used for other things
//! carries stale bytes and fails with `std::bad_alloc`. Both fixtures were
//! written by lbug 0.14.1 with the pre-0.23 adapter schema:
//!
//! - `lbug-0.14.1-clean.lbug`: written by a fresh process, tail zeroed.
//! - `lbug-0.14.1-stale-catalog-tail.lbug`: left at `/tmp/smoke-graph` by the
//!   C API config smoke test; its catalog page ends in stale SQLite schema
//!   text from the same process.
//!
//! No 0.14 writer is linked here (the workspace pins 0.23.0 exactly), so the
//! stores are checked-in files rather than generated, 16 KiB each.
#![cfg(feature = "ladybug")]

use std::path::{Path, PathBuf};

use cognee_graph::{
    GraphDBError, GraphDBTrait, LBUG_STORAGE_VERSION, LadybugAdapter, read_store_storage_version,
};

/// Storage version lbug 0.12–0.16 stamp, 0.14.1 included.
const STORAGE_VERSION_0_14: u64 = 40;

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/ladybug")
        .join(name)
}

/// Copy a fixture into a fresh temp dir, so a test never writes the original.
fn copy_fixture(name: &str) -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("graph");
    std::fs::copy(fixture(name), &path).unwrap();
    (dir, path)
}

#[tokio::test]
async fn the_storage_version_constant_matches_what_the_linked_engine_writes() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("graph");
    let adapter = LadybugAdapter::new(path.to_str().unwrap()).await.unwrap();
    adapter.initialize().await.unwrap();
    adapter.close().await.unwrap();

    assert_eq!(
        read_store_storage_version(&path),
        Some(LBUG_STORAGE_VERSION),
        "bump LBUG_STORAGE_VERSION (and the docs) together with the lbug pin"
    );
    assert_eq!(LBUG_STORAGE_VERSION, lbug::get_storage_version());
}

/// The engine version the error messages and docs name is the pinned one.
#[test]
fn the_linked_engine_is_the_pinned_lbug() {
    let manifest = include_str!("../../../Cargo.toml");
    assert!(
        manifest.contains(&format!("lbug = {{ version = \"={}\"", lbug::VERSION))
            || manifest.contains(&format!("lbug = \"={}\"", lbug::VERSION)),
        "the workspace must pin lbug exactly to the linked {}",
        lbug::VERSION
    );
}

#[test]
fn the_storage_version_reader_needs_a_ladybug_header() {
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(read_store_storage_version(&dir.path().join("absent")), None);
    assert_eq!(read_store_storage_version(dir.path()), None, "a directory");
    let other = dir.path().join("other");
    std::fs::write(&other, b"SQLite format 3\0").unwrap();
    assert_eq!(
        read_store_storage_version(&other),
        None,
        "not a Ladybug store"
    );
    let short = dir.path().join("short");
    std::fs::write(&short, b"LBUG").unwrap();
    assert_eq!(
        read_store_storage_version(&short),
        None,
        "a truncated header"
    );
}

#[tokio::test]
async fn a_clean_0_14_store_opens_and_is_upgraded_in_place() {
    let (_dir, path) = copy_fixture("lbug-0.14.1-clean.lbug");
    assert_eq!(
        read_store_storage_version(&path),
        Some(STORAGE_VERSION_0_14)
    );

    let adapter = LadybugAdapter::new(path.to_str().unwrap())
        .await
        .expect("0.23 opens a 0.14 store whose catalog page tail is zeroed");
    adapter.initialize().await.unwrap();
    assert!(
        adapter.is_empty().await.unwrap(),
        "the fixture holds no rows"
    );
    adapter.close().await.unwrap();

    assert_eq!(
        read_store_storage_version(&path),
        Some(LBUG_STORAGE_VERSION),
        "the first checkpoint rewrites the header, so earlier engines can no longer open it"
    );
}

#[tokio::test]
async fn a_0_14_store_with_a_stale_catalog_tail_is_a_clean_actionable_error() {
    let (_dir, path) = copy_fixture("lbug-0.14.1-stale-catalog-tail.lbug");
    let before = std::fs::read(&path).unwrap();
    let path_str = path.to_str().unwrap();

    // Reaching the assertions at all proves the failed open is an error and
    // not a crash of the test process.
    let err = match LadybugAdapter::new(path_str).await {
        Ok(_) => panic!(
            "lbug 0.23 opened the stale-tail 0.14 store; if a newer lbug fixed the \
             catalog read, update the 0.14 notes in CHANGELOG.md and \
             docs/build/lbug-rebuilds.md and drop this expectation"
        ),
        Err(e) => e,
    };
    let GraphDBError::InitializationError(message) = &err else {
        panic!("expected InitializationError, got {err:?}");
    };
    eprintln!("open error: {message}");
    for needle in [
        "storage version 40",
        "stores written by lbug 0.14",
        "not modified",
        "run cognify again",
        path_str,
    ] {
        assert!(
            message.contains(needle),
            "the error must say {needle:?}; got: {message}"
        );
    }

    assert_eq!(
        std::fs::read(&path).unwrap(),
        before,
        "a failed open must leave the store as it was"
    );

    // The claim taken before the open is released on failure: once the user
    // replaces the store, the same path opens.
    std::fs::remove_file(&path).unwrap();
    let wal = PathBuf::from(format!("{path_str}.wal"));
    if wal.exists() {
        std::fs::remove_file(&wal).unwrap();
    }
    let fresh = LadybugAdapter::new(path_str).await.unwrap();
    fresh.close().await.unwrap();
}

/// Env var naming the store the re-executed test binary holds open in
/// `lock_holder_child` (a test-only process boundary, not a setting).
const LOCK_HOLDER_PATH: &str = "COGNEE_TEST_LADYBUG_LOCK_HOLDER_PATH";

/// Not a test of its own: the child process of
/// `a_store_locked_by_another_process_gets_no_rebuild_advice`. It opens the
/// store (taking lbug's POSIX file lock), says so, and holds it until its
/// stdin closes.
#[tokio::test]
#[ignore = "child process of a_store_locked_by_another_process_gets_no_rebuild_advice"]
#[allow(
    clippy::disallowed_methods,
    reason = "test-only: the parent test passes the store path to its child process"
)]
async fn lock_holder_child() {
    let Ok(path) = std::env::var(LOCK_HOLDER_PATH) else {
        return;
    };
    let adapter = LadybugAdapter::new(&path).await.unwrap();
    println!("LOCKED");
    let mut sink = String::new();
    std::io::Read::read_to_string(&mut std::io::stdin(), &mut sink).unwrap();
    adapter.close().await.unwrap();
}

#[tokio::test]
async fn a_store_locked_by_another_process_gets_no_rebuild_advice() {
    use std::io::BufRead;
    use std::process::{Command, Stdio};

    // A healthy version-40 store another process has open: the refusal is
    // the file lock, and the store must not be called broken.
    let (_dir, path) = copy_fixture("lbug-0.14.1-clean.lbug");
    let path_str = path.to_str().unwrap();
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "lock_holder_child", "--ignored", "--nocapture"])
        .env(LOCK_HOLDER_PATH, path_str)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdout = std::io::BufReader::new(child.stdout.take().unwrap());
    let mut locked = false;
    let mut line = String::new();
    while stdout.read_line(&mut line).unwrap() > 0 {
        if line.contains("LOCKED") {
            locked = true;
            break;
        }
        line.clear();
    }
    assert!(locked, "the child process never opened the store");
    assert_eq!(
        read_store_storage_version(&path),
        Some(STORAGE_VERSION_0_14),
        "the store must still carry version 40 while the child holds it"
    );

    let result = LadybugAdapter::new(path_str).await;
    drop(child.stdin.take());
    // Keep reading, so the child's closing output never hits a closed pipe.
    let mut rest = String::new();
    std::io::Read::read_to_string(&mut stdout, &mut rest).unwrap();
    assert!(
        child.wait().unwrap().success(),
        "the child process failed: {rest}"
    );

    let err = match result {
        Ok(_) => panic!("a store another process holds must not open"),
        Err(e) => e,
    };
    let GraphDBError::InitializationError(message) = &err else {
        panic!("expected InitializationError, got {err:?}");
    };
    eprintln!("open error: {message}");
    assert!(message.contains("Could not set lock"), "{message}");
    for wrong in ["delete", "cognify", "lbug 0.14", "storage version"] {
        assert!(
            !message.contains(wrong),
            "a lock error must not carry {wrong:?}: {message}"
        );
    }
}

#[tokio::test]
async fn a_store_from_a_newer_engine_is_named_as_such_without_delete_advice() {
    // A current store with its header bumped one storage version past this
    // engine, as a newer Ladybug would leave it.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("graph");
    let path_str = path.to_str().unwrap();
    let adapter = LadybugAdapter::new(path_str).await.unwrap();
    adapter.initialize().await.unwrap();
    adapter.close().await.unwrap();
    let mut bytes = std::fs::read(&path).unwrap();
    bytes[4..12].copy_from_slice(&(LBUG_STORAGE_VERSION + 1).to_le_bytes());
    std::fs::write(&path, &bytes).unwrap();

    let err = match LadybugAdapter::new(path_str).await {
        Ok(_) => panic!("lbug must refuse a storage version it does not know"),
        Err(e) => e,
    };
    let GraphDBError::InitializationError(message) = &err else {
        panic!("expected InitializationError, got {err:?}");
    };
    eprintln!("open error: {message}");
    assert!(message.contains("newer Ladybug"), "{message}");
    assert!(message.contains("Upgrade cognee"), "{message}");
    for wrong in ["older", "delete", "lbug 0.14"] {
        assert!(
            !message.contains(wrong),
            "must not say {wrong:?}: {message}"
        );
    }
    assert_eq!(
        std::fs::read(&path).unwrap(),
        bytes,
        "the store must be untouched"
    );
}
