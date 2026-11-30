#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code — panics are acceptable failures"
)]
//! Ladybug stores with storage version 40 (lbug 0.12-0.16) under the linked
//! lbug 0.23.0 (SDK-1694 O12).
//!
//! 0.23 accepts storage version 40, but 0.15+ also reads a catalog section
//! (`graphs`) that 0.14 never wrote, without gating it on the storage
//! version, so it parses whatever bytes follow a 0.14 catalog in its last
//! page. 0.14 does not zero that tail: zeros read as an empty set and the
//! store opens; stale bytes make the open fail (`std::bad_alloc` and others),
//! or, rarely, open with phantom catalog entries or allocate without bound.
//! The adapter therefore refuses every version-40 store before the engine
//! opens it, unless `allow_unsafe_legacy_store` is set. Fixtures, 16 KiB each:
//!
//! - `lbug-0.14.1-clean.lbug`: lbug 0.14.1, a fresh process, tail zeroed.
//! - `lbug-0.14.1-stale-catalog-tail.lbug`: lbug 0.14.1, left at
//!   `/tmp/smoke-graph` by the C API config smoke test; its catalog page ends
//!   in stale SQLite schema text from the same process.
//! - `lbug-0.15.3-clean.lbug`: the `ladybug==0.15.3` Python wheel; also
//!   version 40, and a correct `graphs` set.
//!
//! All three carry the pre-0.23 adapter schema. No 0.14 or 0.15 writer can be
//! linked here (the workspace pins lbug 0.23.0 exactly), so they are
//! checked-in files rather than generated.
#![cfg(feature = "ladybug")]

use std::path::{Path, PathBuf};

use cognee_graph::{
    GraphDBError, GraphDBTrait, LBUG_STORAGE_VERSION, LadybugAdapter, LadybugOpenOptions,
    read_store_storage_version,
};

/// Options that open a version-40 store instead of refusing it.
const UNSAFE: LadybugOpenOptions = LadybugOpenOptions {
    max_db_size: cognee_graph::DEFAULT_MAX_DB_SIZE,
    allow_unsafe_legacy_store: true,
};

/// The fixtures that carry storage version 40.
const V40_FIXTURES: [&str; 3] = [
    "lbug-0.14.1-clean.lbug",
    "lbug-0.14.1-stale-catalog-tail.lbug",
    "lbug-0.15.3-clean.lbug",
];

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

/// Names of the entries in `dir`, sorted.
fn dir_entries(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

#[tokio::test]
async fn every_version_40_store_is_refused_before_the_engine_opens_it() {
    for name in V40_FIXTURES {
        let (dir, path) = copy_fixture(name);
        let before = std::fs::read(&path).unwrap();
        let path_str = path.to_str().unwrap();
        assert_eq!(
            read_store_storage_version(&path),
            Some(STORAGE_VERSION_0_14),
            "{name}"
        );

        for open in [
            LadybugAdapter::new(path_str).await,
            LadybugAdapter::with_options(path_str, LadybugOpenOptions::default()).await,
        ] {
            let err = match open {
                Ok(_) => panic!("{name}: a version-40 store must be refused by default"),
                Err(e) => e,
            };
            let GraphDBError::InitializationError(message) = &err else {
                panic!("{name}: expected InitializationError, got {err:?}");
            };
            for needle in [
                "has storage version 40",
                "refused before opening",
                "the store was not modified",
                "run cognify again",
                "graph.ladybug.allow_unsafe_legacy_store",
                "GRAPH_LADYBUG_ALLOW_UNSAFE_LEGACY_STORE",
                "at your own risk",
                path_str,
            ] {
                assert!(
                    message.contains(needle),
                    "{name}: missing {needle:?}: {message}"
                );
            }
            // The engine never ran, so there is no engine text.
            assert!(!message.contains("Failed to create database"), "{message}");
        }

        assert_eq!(
            std::fs::read(&path).unwrap(),
            before,
            "{name}: store modified"
        );
        assert_eq!(
            dir_entries(dir.path()),
            vec!["graph".to_string()],
            "{name}: the engine must not have created a .wal, .lock or other sidecar"
        );
    }
}

#[tokio::test]
async fn clean_version_40_stores_open_with_the_override_and_are_upgraded() {
    for name in ["lbug-0.14.1-clean.lbug", "lbug-0.15.3-clean.lbug"] {
        let (_dir, path) = copy_fixture(name);
        let adapter = LadybugAdapter::with_options(path.to_str().unwrap(), UNSAFE)
            .await
            .unwrap_or_else(|e| panic!("{name}: the override must open it: {e}"));
        adapter.initialize().await.unwrap();
        assert!(adapter.is_empty().await.unwrap(), "{name}: holds no rows");
        adapter.close().await.unwrap();

        assert_eq!(
            read_store_storage_version(&path),
            Some(LBUG_STORAGE_VERSION),
            "{name}: the first checkpoint rewrites the header, so earlier engines can no \
             longer open it"
        );
        // Upgraded, it opens without the override.
        let adapter = LadybugAdapter::new(path.to_str().unwrap()).await.unwrap();
        adapter.close().await.unwrap();
    }
}

#[tokio::test]
async fn a_stale_tail_store_opened_with_the_override_is_a_clean_actionable_error() {
    let (_dir, path) = copy_fixture("lbug-0.14.1-stale-catalog-tail.lbug");
    let before = std::fs::read(&path).unwrap();
    let path_str = path.to_str().unwrap();

    // Reaching the assertions at all proves the failed open is an error and
    // not a crash of the test process.
    let err = match LadybugAdapter::with_options(path_str, UNSAFE).await {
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
        "Failed to create database",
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
    let adapter = LadybugAdapter::with_options(&path, UNSAFE).await.unwrap();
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

    // With the override, so the open reaches the engine and its lock.
    let result = LadybugAdapter::with_options(path_str, UNSAFE).await;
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
