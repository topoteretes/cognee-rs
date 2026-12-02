#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code — panics are acceptable failures"
)]
//! Older Ladybug stores under the linked engine (SDK-1694 O12, F5).
//!
//! The engine is a LadybugDB `main` commit (see `.cargo/config.toml`) with
//! the upstream fixes for stores lbug 0.12-0.14 wrote
//! (<https://github.com/LadybugDB/ladybug/pull/1743>,
//! <https://github.com/LadybugDB/ladybug/pull/1744>) and storage version 54
//! (<https://github.com/LadybugDB/ladybug/pull/1722>). lbug 0.12-0.16 all stamp
//! storage version 40, but only 0.15+ write a `graphs` catalog set; 0.15+
//! also write a header-format byte (0x02 at offset 44) that 0.14 leaves
//! uninitialised. The engine reads the `graphs` set only when that byte is
//! there, so a 0.14 store opens whatever stale bytes follow its catalog, and
//! is upgraded in place at the first checkpoint. Before the fix, 0.23 parsed
//! those bytes as a `graphs` set and failed, opened with phantom entries, or
//! allocated without bound, so cognee refused such stores before opening.
//!
//! What still fails is a version-40 store whose header has the byte but whose
//! catalog has no `graphs` set: a 0.14 store whose uninitialised byte 44 is
//! 0x02 by chance, or one lbug 0.15/0.16 opened and checkpointed without a
//! catalog change (which rewrote the header and kept the catalog). The
//! engine's length bounds make that a clean exception; the adapter maps it to
//! the rebuild advice. Fixtures:
//!
//! - `lbug-0.14.1-clean.lbug` (16 KiB): lbug 0.14.1, a fresh process, tail
//!   zeroed.
//! - `lbug-0.14.1-stale-catalog-tail.lbug` (16 KiB): lbug 0.14.1, left at
//!   `/tmp/smoke-graph` by the C API config smoke test; its catalog page ends
//!   in stale SQLite schema text from the same process.
//! - `lbug-0.15.3-clean.lbug` (16 KiB): the `ladybug==0.15.3` Python wheel;
//!   also version 40, and a correct `graphs` set.
//! - `lbug-0.23.0-cognee.lbug` (176 KiB): lbug 0.23.0 (storage version 53, what
//!   cognee wrote before this engine), the adapter schema with two `Node`
//!   rows (`alice`, `bob`) and one `EDGE` (`knows`), checkpointed.
//!
//! "clean" refers to the catalog tail only. The 0.15.3 file also carries
//! about 1 KiB of stale writer memory on page 0, heap pointers and hashes
//! with no paths or names, which no reader looks at.
//!
//! None of those writers can be linked here (the workspace pins one engine),
//! so they are checked-in files rather than generated. Every test opens a
//! copy.
#![cfg(feature = "ladybug")]

use std::path::{Path, PathBuf};

use cognee_graph::{
    GraphDBError, GraphDBTrait, LBUG_STORAGE_VERSION, LadybugAdapter, LadybugOpenOptions,
    is_lbug_014_store, read_store_header_format, read_store_storage_version,
};

/// The fixtures lbug 0.14.1 wrote: version 40 without the 0.15+ marker.
const LBUG_014_FIXTURES: [&str; 2] = [
    "lbug-0.14.1-clean.lbug",
    "lbug-0.14.1-stale-catalog-tail.lbug",
];

/// The store lbug 0.23.0 wrote through the adapter's schema.
const LBUG_023_FIXTURE: &str = "lbug-0.23.0-cognee.lbug";

/// Offset of the header-format byte lbug 0.15+ writes (0x02).
const HEADER_FORMAT_OFFSET: usize = 44;

/// Storage version lbug 0.12–0.16 stamp, 0.14.1 included.
const STORAGE_VERSION_0_14: u64 = 40;

/// Storage version lbug 0.23 writes: what cognee wrote before this engine.
const STORAGE_VERSION_0_23: u64 = 53;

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

/// [`copy_fixture`] with the header-format byte at offset 44 set to `byte`.
fn copy_fixture_with_header_format(name: &str, byte: u8) -> (tempfile::TempDir, PathBuf) {
    let (dir, path) = copy_fixture(name);
    let mut bytes = std::fs::read(&path).unwrap();
    bytes[HEADER_FORMAT_OFFSET] = byte;
    std::fs::write(&path, bytes).unwrap();
    (dir, path)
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

/// Every row of `query` against the store at `path`, opened with the engine
/// directly (no adapter), each row's values joined by `|`.
fn engine_rows(path: &Path, query: &str) -> Vec<String> {
    let db = lbug::Database::new(
        path,
        lbug::SystemConfig::default().max_db_size(cognee_graph::DEFAULT_MAX_DB_SIZE),
    )
    .unwrap();
    let conn = lbug::Connection::new(&db).unwrap();
    let mut rows: Vec<String> = conn
        .query(query)
        .unwrap_or_else(|e| panic!("{query}: {e}"))
        .map(|row| {
            row.unwrap()
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect();
    rows.sort();
    rows
}

/// The names of the tables and the graphs in the store's catalog.
fn catalog(path: &Path) -> (Vec<String>, Vec<String>) {
    let tables = engine_rows(path, "CALL SHOW_TABLES() RETURN name");
    let graphs = engine_rows(path, "CALL SHOW_GRAPHS() RETURN *");
    (tables, graphs)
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
        "bump LBUG_STORAGE_VERSION (and the docs) together with the engine pin"
    );
    assert_eq!(LBUG_STORAGE_VERSION, lbug::get_storage_version());
    assert_eq!(LBUG_STORAGE_VERSION, 54, "upstream #1722");
}

/// The `lbug` crate is pinned exactly, and the engine linked into this test
/// is the one `.cargo/config.toml` pins: the LadybugDB commit built by
/// `scripts/build-lbug-engine.sh` while `LBUG_LIBRARY_DIR` is set there, or
/// the release prebuilt `LBUG_VERSION` names once it is gone.
#[test]
fn the_linked_engine_is_the_pinned_one() {
    let manifest = include_str!("../../../Cargo.toml");
    assert!(
        manifest.contains(&format!("lbug = {{ version = \"={}\"", lbug::VERSION))
            || manifest.contains(&format!("lbug = \"={}\"", lbug::VERSION)),
        "the workspace must pin lbug exactly to the linked {}",
        lbug::VERSION
    );

    let config = include_str!("../../../.cargo/config.toml");
    let value_of = |key: &str| {
        config
            .lines()
            .find(|line| line.trim_start().starts_with(&format!("{key} ")))
            .and_then(|line| line.split('"').nth(1))
            .map(str::to_owned)
    };
    match value_of("LBUG_LIBRARY_DIR") {
        Some(dir) => {
            assert_eq!(lbug::LBUG_LIBRARY_SOURCE, "external");
            assert!(
                lbug::LBUG_LIBRARY_DIR.ends_with(&dir),
                "linked {} instead of the pinned {dir}: run scripts/build-lbug-engine.sh and \
                 do not override LBUG_LIBRARY_DIR",
                lbug::LBUG_LIBRARY_DIR
            );
        }
        None => {
            let version = value_of("LBUG_VERSION").expect("LBUG_VERSION pins the release");
            assert_eq!(
                lbug::LBUG_LIBRARY_SOURCE,
                format!("release:LadybugDB/ladybug/v{version}")
            );
        }
    }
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

    // The header-format byte: written by 0.15+, absent (usually 0) in 0.14.
    assert_eq!(
        read_store_header_format(&fixture("lbug-0.15.3-clean.lbug")),
        Some(2)
    );
    assert_eq!(
        read_store_header_format(&fixture(LBUG_023_FIXTURE)),
        Some(2)
    );
    assert_eq!(
        read_store_storage_version(&fixture(LBUG_023_FIXTURE)),
        Some(STORAGE_VERSION_0_23)
    );
    for name in LBUG_014_FIXTURES {
        assert_eq!(read_store_header_format(&fixture(name)), Some(0), "{name}");
        assert!(is_lbug_014_store(&fixture(name)), "{name}");
    }
    assert!(!is_lbug_014_store(&fixture("lbug-0.15.3-clean.lbug")));
    assert!(!is_lbug_014_store(&fixture(LBUG_023_FIXTURE)));
    assert_eq!(
        read_store_header_format(&other),
        None,
        "not a Ladybug store"
    );
    // A version-40 header too short to reach byte 44 counts as missing it.
    let short40 = dir.path().join("short40");
    let mut header = b"LBUG".to_vec();
    header.extend_from_slice(&40u64.to_le_bytes());
    std::fs::write(&short40, &header).unwrap();
    assert_eq!(read_store_header_format(&short40), None);
    assert!(is_lbug_014_store(&short40));
}

/// Open the store at `path` through the adapter, check it holds no rows,
/// close it, and check the header was upgraded.
async fn open_and_upgrade(path: &Path, name: &str) {
    let adapter = LadybugAdapter::new(path.to_str().unwrap())
        .await
        .unwrap_or_else(|e| panic!("{name}: the engine must open it: {e}"));
    adapter.initialize().await.unwrap();
    assert!(adapter.is_empty().await.unwrap(), "{name}: holds no rows");
    adapter.close().await.unwrap();
    assert_eq!(
        read_store_storage_version(path),
        Some(LBUG_STORAGE_VERSION),
        "{name}: the first checkpoint rewrites the header, so earlier engines can no longer \
         open it"
    );
    assert_eq!(read_store_header_format(path), Some(2), "{name}");
}

#[tokio::test]
async fn every_lbug_014_store_opens_without_phantom_graphs_and_is_upgraded_in_place() {
    // What the catalog must look like after the upgrade: the adapter's two
    // tables and no graph at all, exactly what the 0.15.3 store (which
    // has a real, empty `graphs` set) gives after the same upgrade. A phantom
    // entry read out of the stale bytes after a 0.14 catalog would show up
    // here. (A store this engine creates also lists `Node` as a graph: it
    // registers every node table as one at creation, which no upgrade does
    // for an existing table, 0.15 stores included.)
    let (_reference_dir, reference) = copy_fixture("lbug-0.15.3-clean.lbug");
    open_and_upgrade(&reference, "0.15.3").await;
    let expected = catalog(&reference);
    assert_eq!(
        expected,
        (vec!["EDGE".to_string(), "Node".to_string()], Vec::new())
    );

    // The two 0.14.1 fixtures, and each with a junk byte other than 0x02 at
    // offset 44, as 4 of 318 real 0.14 stores carried. The stale-tail store
    // is the one lbug 0.23 failed on (`std::bad_alloc`).
    let cases = [
        (LBUG_014_FIXTURES[0], None),
        (LBUG_014_FIXTURES[1], None),
        (LBUG_014_FIXTURES[0], Some(0x23)),
        (LBUG_014_FIXTURES[1], Some(0x23)),
    ];
    for (fixture_name, patch) in cases {
        let (dir, path) = match patch {
            None => copy_fixture(fixture_name),
            Some(byte) => copy_fixture_with_header_format(fixture_name, byte),
        };
        let name = format!("{fixture_name} (byte 44 = {patch:?})");
        assert!(is_lbug_014_store(&path), "{name}");

        open_and_upgrade(&path, &name).await;
        assert_eq!(
            catalog(&path),
            expected,
            "{name}: no phantom catalog entries"
        );

        // Upgraded, it opens again like any current store.
        let adapter = LadybugAdapter::new(path.to_str().unwrap()).await.unwrap();
        adapter.close().await.unwrap();
        assert_eq!(
            dir_entries(dir.path()),
            ["graph"],
            "{name}: no sidecar left"
        );
    }
}

#[tokio::test]
async fn a_0_15_store_opens_and_is_upgraded() {
    // Version 40 too, but lbug 0.15+ wrote it: the header marker and the
    // `graphs` set are there (so are Python cognee v1.0.4-v1.4.x stores).
    let (_dir, path) = copy_fixture("lbug-0.15.3-clean.lbug");
    assert_eq!(
        read_store_storage_version(&path),
        Some(STORAGE_VERSION_0_14)
    );
    open_and_upgrade(&path, "0.15.3").await;
}

#[tokio::test]
async fn a_store_lbug_0_23_wrote_opens_with_its_data_and_is_upgraded_to_54() {
    // Storage version 53: every store cognee wrote since the lbug 0.23
    // upgrade, and Python cognee's on ladybug 0.23.
    let (dir, path) = copy_fixture(LBUG_023_FIXTURE);
    assert_eq!(
        read_store_storage_version(&path),
        Some(STORAGE_VERSION_0_23)
    );
    let path_str = path.to_str().unwrap();

    let adapter = LadybugAdapter::new(path_str).await.unwrap();
    adapter.initialize().await.unwrap();
    let (nodes, edges) = adapter.get_graph_data().await.unwrap();
    let mut ids: Vec<String> = nodes.into_iter().map(|(id, _)| id).collect();
    ids.sort();
    assert_eq!(ids, ["alice", "bob"]);
    assert_eq!(edges.len(), 1);
    let alice = adapter.get_node("alice").await.unwrap().expect("alice");
    assert_eq!(alice.get("name"), Some(&serde_json::json!("Alice")));
    assert!(adapter.has_edge("alice", "bob", "knows").await.unwrap());
    // A write after the upgrade lands too.
    adapter
        .add_nodes_raw(vec![
            serde_json::json!({"id": "carol", "name": "Carol", "type": "Person"}),
        ])
        .await
        .unwrap();
    adapter.close().await.unwrap();
    assert_eq!(
        read_store_storage_version(&path),
        Some(LBUG_STORAGE_VERSION),
        "53 -> 54 at the first checkpoint: lbug 0.23 can no longer open it"
    );

    // Reopened at 54, the data is all there.
    let adapter = LadybugAdapter::new(path_str).await.unwrap();
    assert!(adapter.get_node("carol").await.unwrap().is_some());
    assert!(adapter.has_edge("alice", "bob", "knows").await.unwrap());
    adapter.close().await.unwrap();
    assert_eq!(dir_entries(dir.path()), ["graph"]);
}

#[tokio::test]
async fn a_clean_0_14_store_with_the_marker_opens() {
    // The header claims a `graphs` set, and the zeroed tail reads as an
    // empty one: what a clean 0.14 store that lbug 0.16 checkpointed looks
    // like. Only the stale-tail variant below fails.
    let (_dir, path) = copy_fixture_with_header_format(LBUG_014_FIXTURES[0], 0x02);
    assert!(!is_lbug_014_store(&path));
    open_and_upgrade(&path, "clean, byte 44 = 0x02").await;
}

#[tokio::test]
async fn the_residual_0_14_case_is_a_clean_actionable_error() {
    // A 0.14 stale-tail store whose header has the 0.15+ marker: the junk
    // byte 44 is 0x02 by chance (0 of 318 real 0.14 stores), or lbug
    // 0.15/0.16 opened and checkpointed it without a catalog change (header
    // rewritten, old catalog kept; those releases parsed the same bytes to
    // open it). The engine then reads the stale tail as a `graphs` set; its
    // length bounds turn that into an exception. Reaching the assertions at
    // all proves the failed open is an error and not a crash or an
    // out-of-memory kill of the test process.
    let (dir, path) = copy_fixture_with_header_format(LBUG_014_FIXTURES[1], 0x02);
    let before = std::fs::read(&path).unwrap();
    let path_str = path.to_str().unwrap();
    assert!(!is_lbug_014_store(&path));

    #[allow(deprecated, reason = "the deprecated override must change nothing")]
    let old_override = LadybugOpenOptions {
        allow_unsafe_legacy_store: true,
        ..LadybugOpenOptions::default()
    };
    for open in [
        LadybugAdapter::new(path_str).await,
        LadybugAdapter::with_options(path_str, old_override).await,
    ] {
        let err = match open {
            Ok(_) => panic!(
                "the engine opened the residual stale-tail store; if a newer Ladybug reads \
                 it, update the residual notes in CHANGELOG.md and \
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
            "has storage version 40 with the lbug 0.15+ header marker",
            "opened and checkpointed",
            "by chance",
            "the store was not modified",
            "sidecar next to it",
            "run cognify again",
            "lbug-rebuilds.md#stores-written-by-lbug-014",
            path_str,
        ] {
            assert!(
                message.contains(needle),
                "the error must say {needle:?}; got: {message}"
            );
        }
        assert!(!message.contains("refused before opening"), "{message}");
    }

    assert_eq!(
        std::fs::read(&path).unwrap(),
        before,
        "a failed open must leave the store as it was"
    );
    assert_eq!(
        dir_entries(dir.path()),
        ["graph"],
        "a failed open must leave no sidecar"
    );

    // The claim taken before the open is released on failure: once the user
    // replaces the store, the same path opens.
    std::fs::remove_file(&path).unwrap();
    let fresh = LadybugAdapter::new(path_str).await.unwrap();
    fresh.close().await.unwrap();
}

#[tokio::test]
async fn the_deprecated_override_changes_nothing() {
    #[allow(deprecated, reason = "the deprecated override must change nothing")]
    let old_override = LadybugOpenOptions {
        allow_unsafe_legacy_store: true,
        ..LadybugOpenOptions::default()
    };
    for name in LBUG_014_FIXTURES {
        let (_dir, path) = copy_fixture(name);
        let adapter = LadybugAdapter::with_options(path.to_str().unwrap(), old_override)
            .await
            .unwrap_or_else(|e| panic!("{name}: {e}"));
        adapter.close().await.unwrap();
        assert_eq!(
            read_store_storage_version(&path),
            Some(LBUG_STORAGE_VERSION),
            "{name}"
        );
    }
}

#[cfg(unix)]
/// Env var naming the store the re-executed test binary holds open in
/// `lock_holder_child` (a test-only process boundary, not a setting).
const LOCK_HOLDER_PATH: &str = "COGNEE_TEST_LADYBUG_LOCK_HOLDER_PATH";

#[cfg(unix)]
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

#[cfg(unix)]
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
