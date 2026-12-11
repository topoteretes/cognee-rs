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
//! - `lbug-0.14.1-pending-wal.lbug` with `lbug-0.14.1-pending-wal.lbug.wal`
//!   (16 KiB + 1.4 KiB): the `real_ladybug==0.14.1` wheel created the adapter
//!   schema and closed the store (checkpointed), then a second process
//!   committed three `Node` rows (`n0`..`n2`) and two `EDGE`s and was killed
//!   with `SIGKILL`, so the commits are only in the WAL. lbug 0.14.1 reopens
//!   it with all three nodes and both edges.
//! - `lbug-0.15.3-pending-wal.lbug` with its `.wal`: the same with the
//!   `ladybug==0.15.3` wheel (version 40 with the header marker), which also
//!   replays it in full itself.
//! - `lbug-0.14.1-clean.lbug.upgrade-killed.wal` and `.shadow`, and the same
//!   for `lbug-0.15.3-clean.lbug`: what this adapter's open-time upgrade
//!   checkpoint left when its process was killed (`strace -e
//!   inject=pwrite64:signal=SIGKILL`) at the first write to the main file,
//!   after the engine had written and synced its 58-byte WAL (one
//!   `CHECKPOINT` record) and its `.shadow`. The main file was still byte for
//!   byte the clean fixture, so only the sidecars are checked in.
//! - `lbug-0.15.3-clean.lbug.lbug-0.23.0.wal` (1.4 KiB): the `ladybug==0.23.0`
//!   wheel opened a copy of `lbug-0.15.3-clean.lbug`, committed five `Node`
//!   rows (`x100`..`x104`) and was killed; lbug 0.23 keeps an older store's
//!   header until its first checkpoint, so the main file was unchanged.
//!
//! The linked engine does not replay a WAL lbug 0.12-0.17 wrote (it drops
//! it), so the adapter refuses a version-40 store next to one before
//! opening. It replays the length-prefixed WAL format of lbug 0.18 and later,
//! its own included, also next to a version-40 header.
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
    GraphDBError, GraphDBTrait, LADYBUG_SIDECAR_SUFFIXES, LBUG_STORAGE_VERSION, LadybugAdapter,
    LadybugOpenOptions, is_lbug_014_store, read_store_header_format, read_store_storage_version,
    remove_legacy_store,
};

/// The fixtures lbug 0.14.1 wrote: version 40 without the 0.15+ marker.
const LBUG_014_FIXTURES: [&str; 2] = [
    "lbug-0.14.1-clean.lbug",
    "lbug-0.14.1-stale-catalog-tail.lbug",
];

/// Version-40 stores left with commits only in their `.wal` (a killed
/// process), one per writer: lbug 0.14.1 and ladybug 0.15.3.
const PENDING_WAL_FIXTURES: [&str; 2] = [
    "lbug-0.14.1-pending-wal.lbug",
    "lbug-0.15.3-pending-wal.lbug",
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

/// [`copy_fixture`] of a [`PENDING_WAL_FIXTURES`] store with its WAL next to
/// it, at `<path>{wal_suffix}`.
fn copy_fixture_with_wal(name: &str, wal_suffix: &str) -> (tempfile::TempDir, PathBuf) {
    let (dir, path) = copy_fixture(name);
    std::fs::copy(
        fixture(&format!("{name}.wal")),
        format!("{}{wal_suffix}", path.display()),
    )
    .unwrap();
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
/// `scripts/build-lbug-engine.sh` while `LBUG_LIBRARY_DIR` is set there (its
/// `.complete` stamp names that commit), or the release prebuilt
/// `LBUG_VERSION` names once it is gone.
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
            // The directory's name is only a name: the build script writes the
            // commit it built into `<engine>/.complete`, so a stale or
            // hand-made directory under the right name does not pass.
            let commit = dir
                .trim_end_matches("/lib")
                .rsplit('/')
                .next()
                .expect("LBUG_LIBRARY_DIR ends in <commit>/lib");
            let complete = Path::new(lbug::LBUG_LIBRARY_DIR).join("../.complete");
            let built = std::fs::read_to_string(&complete).unwrap_or_else(|e| {
                panic!(
                    "{}: {e}; rebuild the engine with scripts/build-lbug-engine.sh",
                    complete.display()
                )
            });
            assert_eq!(
                built.trim(),
                commit,
                "{} names another commit than the pin",
                complete.display()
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

    // A healthy store another process has open (a version-40 one, which the
    // child's open upgrades at once): the refusal is the file lock, and the
    // store must not be called broken.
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
        Some(LBUG_STORAGE_VERSION),
        "the child's open checkpoints a version-40 store at once"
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

/// Every file in `dir` with its bytes, sorted by name.
fn dir_contents(dir: &Path) -> Vec<(String, Vec<u8>)> {
    dir_entries(dir)
        .into_iter()
        .map(|name| {
            let bytes = std::fs::read(dir.join(&name)).unwrap();
            (name, bytes)
        })
        .collect()
}

#[tokio::test]
async fn the_linked_engine_drops_a_version_40_wal() {
    // Why the adapter refuses these stores: opened by the engine directly,
    // each one opens without error, without the commits its WAL holds (lbug
    // 0.14.1 and ladybug 0.15.3 reopen them with three nodes), and the WAL is
    // gone. If this fails, the engine replays an lbug 0.12-0.17 WAL now: drop the
    // refusal (`refuse_version_40_wal`) and update CHANGELOG.md and
    // docs/build/lbug-rebuilds.md.
    for name in PENDING_WAL_FIXTURES {
        let (dir, path) = copy_fixture_with_wal(name, ".wal");
        assert_eq!(
            engine_rows(&path, "MATCH (n:Node) RETURN count(n)"),
            ["0"],
            "{name}: the WAL's three nodes"
        );
        assert_eq!(
            read_store_storage_version(&path),
            Some(LBUG_STORAGE_VERSION),
            "{name}: and the store is upgraded"
        );
        assert_eq!(dir_entries(dir.path()), ["graph"], "{name}: WAL deleted");
    }
}

#[tokio::test]
async fn opening_a_version_40_store_upgrades_it_before_anything_is_written() {
    // The open checkpoints at once, so a process killed after writing, before
    // any later checkpoint, leaves a current header next to its WAL, and its
    // commits replay.
    for name in [LBUG_014_FIXTURES[0], "lbug-0.15.3-clean.lbug"] {
        let (_dir, path) = copy_fixture(name);
        let adapter = LadybugAdapter::new(path.to_str().unwrap()).await.unwrap();
        assert_eq!(
            read_store_storage_version(&path),
            Some(LBUG_STORAGE_VERSION),
            "{name}: upgraded at the open"
        );
        adapter
            .add_nodes_raw(vec![
                serde_json::json!({"id": "carol", "name": "Carol", "type": "Person"}),
            ])
            .await
            .unwrap();
        // What a killed process leaves: the store and its WAL as they are now.
        let killed = tempfile::tempdir().unwrap();
        let copy = killed.path().join("graph");
        std::fs::copy(&path, &copy).unwrap();
        let wal = std::fs::read(format!("{}.wal", path.display())).unwrap();
        assert!(!wal.is_empty(), "{name}: the write is only in the WAL");
        std::fs::write(format!("{}.wal", copy.display()), wal).unwrap();
        adapter.close().await.unwrap();

        let reopened = LadybugAdapter::new(copy.to_str().unwrap())
            .await
            .unwrap_or_else(|e| panic!("{name}: {e}"));
        assert!(
            reopened.get_node("carol").await.unwrap().is_some(),
            "{name}: the WAL's commit replays"
        );
        reopened.close().await.unwrap();
    }
}

#[tokio::test]
async fn a_version_40_store_with_a_pending_wal_is_refused_and_left_untouched() {
    #[allow(deprecated, reason = "the deprecated override must change nothing")]
    let old_override = LadybugOpenOptions {
        allow_unsafe_legacy_store: true,
        ..LadybugOpenOptions::default()
    };
    for name in PENDING_WAL_FIXTURES {
        for wal_suffix in [".wal", ".wal.checkpoint"] {
            let (dir, path) = copy_fixture_with_wal(name, wal_suffix);
            let path_str = path.to_str().unwrap();
            let before = dir_contents(dir.path());
            for open in [
                LadybugAdapter::new(path_str).await,
                LadybugAdapter::with_options(path_str, old_override).await,
            ] {
                let err = match open {
                    Ok(_) => panic!("{name} {wal_suffix}: must be refused"),
                    Err(e) => e,
                };
                let GraphDBError::InitializationError(message) = &err else {
                    panic!("expected InitializationError, got {err:?}");
                };
                for needle in [
                    "has storage version 40",
                    &format!("{path_str}{wal_suffix}"),
                    "not in the record format of lbug 0.18 and later",
                    "cannot replay a WAL in that format",
                    "refused before opening and nothing was modified",
                    "open and close the store once with the build that wrote it",
                    &format!("delete {path_str}.wal and {path_str}.wal.checkpoint"),
                    "run cognify again",
                    "prune_system",
                    "lbug-rebuilds.md#stores-written-by-lbug-014",
                ] {
                    assert!(
                        message.contains(needle),
                        "{name} {wal_suffix}: missing {needle:?}: {message}"
                    );
                }
            }
            assert_eq!(
                dir_contents(dir.path()),
                before,
                "{name} {wal_suffix}: the store and its WAL are untouched"
            );
        }
    }
}

#[tokio::test]
async fn deleting_the_wal_accepts_the_loss_and_an_empty_wal_is_no_reason_to_refuse() {
    for name in PENDING_WAL_FIXTURES {
        // The documented way to accept the loss: delete the WAL.
        let (dir, path) = copy_fixture_with_wal(name, ".wal");
        std::fs::remove_file(format!("{}.wal", path.display())).unwrap();
        open_and_upgrade(&path, name).await;
        assert_eq!(dir_entries(dir.path()), ["graph"], "{name}");

        // An empty WAL holds no commits.
        let (_dir, path) = copy_fixture(name);
        std::fs::write(format!("{}.wal", path.display()), b"").unwrap();
        open_and_upgrade(&path, name).await;
    }

    // A non-empty WAL next to a store of another version is the engine's to
    // replay: a copy of a 0.23 store and its WAL, taken while the writer still
    // had them open (as a killed process leaves them), opens with the WAL's
    // commit.
    let (_dir, path) = copy_fixture(LBUG_023_FIXTURE);
    let adapter = LadybugAdapter::new(path.to_str().unwrap()).await.unwrap();
    adapter
        .add_nodes_raw(vec![
            serde_json::json!({"id": "carol", "name": "Carol", "type": "Person"}),
        ])
        .await
        .unwrap();
    let killed = tempfile::tempdir().unwrap();
    let copy = killed.path().join("graph");
    std::fs::copy(&path, &copy).unwrap();
    std::fs::copy(
        format!("{}.wal", path.display()),
        format!("{}.wal", copy.display()),
    )
    .unwrap();
    adapter.close().await.unwrap();
    assert_eq!(
        read_store_storage_version(&copy),
        Some(STORAGE_VERSION_0_23)
    );
    let adapter = LadybugAdapter::new(copy.to_str().unwrap()).await.unwrap();
    assert!(adapter.get_node("carol").await.unwrap().is_some());
    adapter.close().await.unwrap();
}

/// [`copy_fixture`] of the store `name`, with each sidecar fixture
/// `<name><fixture_suffix>` copied next to it as `<path><suffix>`.
fn copy_fixture_with_sidecars(
    name: &str,
    sidecars: &[(&str, &str)],
) -> (tempfile::TempDir, PathBuf) {
    let (dir, path) = copy_fixture(name);
    for (fixture_suffix, suffix) in sidecars {
        std::fs::copy(
            fixture(&format!("{name}{fixture_suffix}")),
            format!("{}{suffix}", path.display()),
        )
        .unwrap();
    }
    (dir, path)
}

#[tokio::test]
async fn a_store_left_by_an_interrupted_upgrade_checkpoint_opens() {
    // The open-time upgrade checkpoint writes and syncs the engine's WAL and
    // `.shadow` before it rewrites the main file. A process killed between
    // the two leaves a version-40 header next to a WAL in the engine's own
    // format: neither refused nor removed, and the engine completes the
    // checkpoint.
    for name in [LBUG_014_FIXTURES[0], "lbug-0.15.3-clean.lbug"] {
        let (dir, path) = copy_fixture_with_sidecars(
            name,
            &[
                (".upgrade-killed.wal", ".wal"),
                (".upgrade-killed.shadow", ".shadow"),
            ],
        );
        for lock in [".checkpoint.intent.lock", ".checkpoint.apply.lock"] {
            std::fs::write(format!("{}{lock}", path.display()), b"").unwrap();
        }
        let path_str = path.to_str().unwrap();
        assert_eq!(
            read_store_storage_version(&path),
            Some(STORAGE_VERSION_0_14)
        );
        let before = dir_contents(dir.path());
        assert!(!remove_legacy_store(path_str).unwrap(), "{name}: kept");
        assert_eq!(dir_contents(dir.path()), before, "{name}: untouched");

        open_and_upgrade(&path, name).await;
        assert_eq!(
            catalog(&path),
            (vec!["EDGE".to_string(), "Node".to_string()], Vec::new()),
            "{name}"
        );
        assert_eq!(dir_entries(dir.path()), ["graph"], "{name}");
    }
}

#[tokio::test]
async fn a_version_40_store_with_a_wal_lbug_0_23_wrote_opens_with_its_commits() {
    // lbug 0.18-0.23 keep an older store's header until their first
    // checkpoint, so a cognee-rs build on lbug 0.23 or Python cognee on
    // ladybug 0.23 killed before it leaves a version-40 header next to a WAL
    // in the format the engine replays.
    let (dir, path) =
        copy_fixture_with_sidecars("lbug-0.15.3-clean.lbug", &[(".lbug-0.23.0.wal", ".wal")]);
    let path_str = path.to_str().unwrap();
    assert_eq!(
        read_store_storage_version(&path),
        Some(STORAGE_VERSION_0_14)
    );
    assert!(!remove_legacy_store(path_str).unwrap(), "kept");

    let adapter = LadybugAdapter::new(path_str).await.unwrap();
    let (nodes, _) = adapter.get_graph_data().await.unwrap();
    let mut ids: Vec<String> = nodes.into_iter().map(|(id, _)| id).collect();
    ids.sort();
    assert_eq!(ids, ["x100", "x101", "x102", "x103", "x104"]);
    adapter.close().await.unwrap();
    assert_eq!(
        read_store_storage_version(&path),
        Some(LBUG_STORAGE_VERSION)
    );
    assert_eq!(dir_entries(dir.path()), ["graph"]);
}

#[tokio::test]
async fn remove_legacy_store_deletes_only_a_refused_store_nobody_holds() {
    // Version-40 stores without a pending WAL open, so they are not removed.
    for name in ["lbug-0.15.3-clean.lbug", LBUG_014_FIXTURES[0]] {
        let (_d, path) = copy_fixture(name);
        let before = std::fs::read(&path).unwrap();
        assert!(
            !remove_legacy_store(path.to_str().unwrap()).unwrap(),
            "{name}"
        );
        assert_eq!(std::fs::read(&path).unwrap(), before, "{name}");
    }

    // A refused store and its sidecars go; the path then opens fresh.
    for name in PENDING_WAL_FIXTURES {
        let (dir, path) = copy_fixture_with_wal(name, ".wal");
        let path_str = path.to_str().unwrap();
        for suffix in LADYBUG_SIDECAR_SUFFIXES {
            if suffix != ".wal" {
                std::fs::write(format!("{path_str}{suffix}"), b"x").unwrap();
            }
        }
        assert!(
            LadybugAdapter::new(path_str).await.is_err(),
            "{name}: refused"
        );
        assert!(remove_legacy_store(path_str).unwrap(), "{name}");
        assert!(
            dir_entries(dir.path()).is_empty(),
            "{name}: everything removed"
        );
        let fresh = LadybugAdapter::new(path_str).await.unwrap();
        fresh.close().await.unwrap();
        assert_eq!(
            read_store_storage_version(&path),
            Some(LBUG_STORAGE_VERSION)
        );

        // A current store is never removed.
        assert!(!remove_legacy_store(path_str).unwrap(), "{name}: kept");
        assert!(path.exists());
    }

    // Nothing there: nothing to do.
    let dir = tempfile::tempdir().unwrap();
    assert!(!remove_legacy_store(dir.path().join("none").to_str().unwrap()).unwrap());
}

#[cfg(unix)]
/// Env var naming the store `lock_probe_child` tries to open.
const LOCK_PROBE_PATH: &str = "COGNEE_TEST_LADYBUG_LOCK_PROBE_PATH";

#[cfg(unix)]
/// Not a test of its own: the child process of [`probe_from_another_process`].
/// It tries to open the store and prints what happened.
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
    match LadybugAdapter::new(&path).await {
        Ok(adapter) => {
            println!("PROBE:OPENED");
            adapter.close().await.unwrap();
        }
        Err(e) if e.to_string().contains("Could not set lock") => println!("PROBE:LOCKED_OUT"),
        Err(e) => println!("PROBE:OTHER {e}"),
    }
}

#[cfg(unix)]
/// Whether another process can open the store at `path`: `PROBE:OPENED`,
/// `PROBE:LOCKED_OUT` (lbug's file lock is held), or `PROBE:OTHER …`.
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
#[tokio::test]
async fn remove_legacy_store_never_drops_the_lock_of_a_store_this_process_has_open() {
    // A store this process has open, with writes in its WAL. Removal must
    // not open and close a descriptor on it, or POSIX drops lbug's fcntl
    // lock and a second process could open the store next to ours.
    let (_d, path) = copy_fixture(LBUG_014_FIXTURES[0]);
    let path_str = path.to_str().unwrap();
    let adapter = LadybugAdapter::new(path_str).await.unwrap();
    adapter
        .add_nodes_raw(vec![
            serde_json::json!({"id": "a", "name": "A", "type": "T"}),
        ])
        .await
        .unwrap();
    assert_eq!(probe_from_another_process(&path), "PROBE:LOCKED_OUT");

    assert!(!remove_legacy_store(path_str).unwrap());
    assert_eq!(
        probe_from_another_process(&path),
        "PROBE:LOCKED_OUT",
        "the lock must survive remove_legacy_store"
    );
    assert!(adapter.get_node("a").await.unwrap().is_some());
    adapter.close().await.unwrap();
    assert!(path.exists(), "left to its engine");
}

#[cfg(unix)]
#[tokio::test]
async fn remove_legacy_store_leaves_a_store_another_process_holds() {
    use std::io::BufRead;
    use std::process::{Command, Stdio};

    let (_dir, path) = copy_fixture(LBUG_014_FIXTURES[0]);
    let path_str = path.to_str().unwrap();
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "lock_holder_child", "--ignored", "--nocapture"])
        .env(LOCK_HOLDER_PATH, path_str)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdout = std::io::BufReader::new(child.stdout.take().unwrap());
    let mut line = String::new();
    while stdout.read_line(&mut line).unwrap() > 0 && !line.contains("LOCKED") {
        line.clear();
    }
    assert!(line.contains("LOCKED"), "the child never opened the store");
    let before = std::fs::read(&path).unwrap();

    let result = remove_legacy_store(path_str);
    // Compared while the child still holds the store: on close its engine
    // checkpoints and rewrites the header.
    let after = std::fs::read(&path).unwrap();

    drop(child.stdin.take());
    let mut rest = String::new();
    std::io::Read::read_to_string(&mut stdout, &mut rest).unwrap();
    assert!(child.wait().unwrap().success(), "child failed: {rest}");

    let err = result.expect_err("a store another process holds must not be removed");
    assert!(
        err.to_string().contains("in use by another process"),
        "{err}"
    );
    assert_eq!(after, before, "nothing deleted or truncated");
    assert!(path.exists());
}

#[cfg(unix)]
#[tokio::test]
async fn remove_legacy_store_refuses_a_symlinked_refused_store() {
    let (dir, target) = copy_fixture_with_wal(PENDING_WAL_FIXTURES[0], ".wal");
    let link = dir.path().join("link");
    std::os::unix::fs::symlink(&target, &link).unwrap();
    std::fs::copy(
        format!("{}.wal", target.display()),
        format!("{}.wal", link.display()),
    )
    .unwrap();
    let err = remove_legacy_store(link.to_str().unwrap()).expect_err("a link is refused");
    assert!(err.to_string().contains("symbolic link"), "{err}");
    assert!(link.exists() && target.exists(), "nothing deleted");

    // A link to a current store is simply not a refused store.
    let fresh = dir.path().join("fresh");
    let adapter = LadybugAdapter::new(fresh.to_str().unwrap()).await.unwrap();
    adapter.close().await.unwrap();
    let link54 = dir.path().join("link54");
    std::os::unix::fs::symlink(&fresh, &link54).unwrap();
    assert!(!remove_legacy_store(link54.to_str().unwrap()).unwrap());
    assert!(link54.exists() && fresh.exists());
}

#[cfg(unix)]
#[tokio::test]
async fn remove_legacy_store_leaves_a_read_only_refused_store() {
    use std::os::unix::fs::PermissionsExt;
    let (_dir, path) = copy_fixture_with_wal(PENDING_WAL_FIXTURES[0], ".wal");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o444)).unwrap();
    // Not openable read-write (unless the test runs as root, which ignores
    // the mode): nothing this can lock, so it is left for a manual delete.
    if std::fs::OpenOptions::new().write(true).open(&path).is_ok() {
        return;
    }
    assert!(!remove_legacy_store(path.to_str().unwrap()).unwrap());
    assert!(path.exists());
}

#[cfg(unix)]
/// A `.wal` another database wrote: the WAL of a store at a different path,
/// copied while its writes were still un-checkpointed.
async fn foreign_wal() -> Vec<u8> {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("other");
    let adapter = LadybugAdapter::new(path.to_str().unwrap()).await.unwrap();
    adapter.initialize().await.unwrap();
    let nodes: Vec<_> = (0..200)
        .map(|i| serde_json::json!({"id": format!("n{i}"), "name": "N", "type": "T"}))
        .collect();
    adapter.add_nodes_raw(nodes).await.unwrap();
    let wal = std::fs::read(format!("{}.wal", path.display())).unwrap();
    adapter.close().await.unwrap();
    assert!(!wal.is_empty(), "the writes must still be in the WAL");
    wal
}

#[cfg(unix)]
#[tokio::test]
async fn a_failed_sidecar_removal_keeps_the_store_and_a_rerun_finishes() {
    // The sidecars go before the store is touched, and the WAL ones last:
    // when one cannot be removed, the store still matches, so the rerun
    // recognises it again.
    for name in PENDING_WAL_FIXTURES {
        let (dir, path) = copy_fixture_with_wal(name, ".wal");
        let path_str = path.to_str().unwrap();
        let bytes = std::fs::read(&path).unwrap();
        // A non-empty directory where `.shadow` should be: unlink fails.
        let shadow = PathBuf::from(format!("{path_str}.shadow"));
        std::fs::create_dir(&shadow).unwrap();
        std::fs::write(shadow.join("blocker"), b"x").unwrap();

        let err = remove_legacy_store(path_str).expect_err("the sidecar cannot be removed");
        assert!(err.to_string().contains(".shadow"), "{name}: {err}");
        assert_eq!(
            std::fs::read(&path).unwrap(),
            bytes,
            "{name}: the store is untouched until every sidecar is gone"
        );
        assert!(
            Path::new(&format!("{path_str}.wal")).exists(),
            "{name}: the WAL goes last"
        );

        // Fix the cause and run it again: everything goes.
        std::fs::remove_dir_all(&shadow).unwrap();
        assert!(remove_legacy_store(path_str).unwrap(), "{name}: the rerun");
        assert!(
            dir_entries(dir.path()).is_empty(),
            "{name}: the store and every sidecar removed: {:?}",
            dir_entries(dir.path())
        );
        let fresh = LadybugAdapter::new(path_str).await.unwrap();
        fresh.close().await.unwrap();
        assert_eq!(
            read_store_storage_version(&path),
            Some(LBUG_STORAGE_VERSION),
            "{name}: the next open creates a current store"
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn an_empty_store_left_with_sidecars_is_removed() {
    // What an interrupted removal can leave: an empty store next to old
    // sidecars. The engine cannot open it (it refuses a WAL another database
    // wrote), so the removal treats it as what is left of a refused store.
    let wal = foreign_wal().await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("graph");
    let path_str = path.to_str().unwrap();
    std::fs::write(&path, b"").unwrap();
    std::fs::write(format!("{path_str}.wal"), &wal).unwrap();
    std::fs::write(format!("{path_str}.shadow"), b"x").unwrap();

    assert!(remove_legacy_store(path_str).unwrap());
    assert!(
        dir_entries(dir.path()).is_empty(),
        "{:?}",
        dir_entries(dir.path())
    );
    let fresh = LadybugAdapter::new(path_str).await.unwrap();
    fresh.close().await.unwrap();
    assert_eq!(
        read_store_storage_version(&path),
        Some(LBUG_STORAGE_VERSION)
    );

    // Without the cleanup, that foreign WAL is what wedges the path.
    let wedged_dir = tempfile::tempdir().unwrap();
    let wedged = wedged_dir.path().join("graph");
    std::fs::write(format!("{}.wal", wedged.display()), &wal).unwrap();
    let Err(err) = LadybugAdapter::new(wedged.to_str().unwrap()).await else {
        panic!("the engine refuses a WAL another database wrote");
    };
    assert!(err.to_string().contains("does not match"), "{err}");

    // An empty file with no sidecars is not ours to remove: the engine
    // initialises it as a fresh store.
    let empty_dir = tempfile::tempdir().unwrap();
    let empty = empty_dir.path().join("graph");
    std::fs::write(&empty, b"").unwrap();
    assert!(!remove_legacy_store(empty.to_str().unwrap()).unwrap());
    assert!(empty.exists());
}

#[cfg(unix)]
#[tokio::test]
async fn an_empty_symlinked_store_with_sidecars_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("target");
    std::fs::write(&target, b"").unwrap();
    let link = dir.path().join("link");
    std::os::unix::fs::symlink(&target, &link).unwrap();
    std::fs::write(format!("{}.wal", link.display()), b"x").unwrap();
    let err = remove_legacy_store(link.to_str().unwrap()).expect_err("a link is refused");
    assert!(err.to_string().contains("symbolic link"), "{err}");
    assert_eq!(dir_entries(dir.path()), ["link", "link.wal", "target"]);
}

/// Storage version lbug 0.17.0 and 0.17.1 stamp: still the WAL format
/// without record lengths.
const STORAGE_VERSION_0_17: u64 = 41;

/// [`copy_fixture_with_wal`] with the header's storage version set to
/// `version`.
fn copy_fixture_with_wal_at_version(
    name: &str,
    wal_suffix: &str,
    version: u64,
) -> (tempfile::TempDir, PathBuf) {
    let (dir, path) = copy_fixture_with_wal(name, wal_suffix);
    let mut bytes = std::fs::read(&path).unwrap();
    bytes[4..12].copy_from_slice(&version.to_le_bytes());
    std::fs::write(&path, &bytes).unwrap();
    (dir, path)
}

/// lbug 0.17 (storage version 41) still wrote WAL records without a length,
/// which the linked engine drops: such a store with a pending WAL is refused
/// like a version-40 one, left untouched, and `remove_legacy_store` removes it.
#[tokio::test]
async fn a_version_41_store_with_a_pending_wal_is_refused_and_removable() {
    for name in PENDING_WAL_FIXTURES {
        let (dir, path) = copy_fixture_with_wal_at_version(name, ".wal", STORAGE_VERSION_0_17);
        let path_str = path.to_str().unwrap();
        let before = dir_contents(dir.path());
        let err = match LadybugAdapter::new(path_str).await {
            Ok(_) => panic!("{name}: a version-41 store with an lbug 0.17 WAL must be refused"),
            Err(e) => e,
        };
        let GraphDBError::InitializationError(message) = &err else {
            panic!("expected InitializationError, got {err:?}");
        };
        for needle in [
            "has storage version 41",
            "written by lbug 0.17",
            "cannot replay a WAL in that format",
            "refused before opening and nothing was modified",
        ] {
            assert!(
                message.contains(needle),
                "{name}: missing {needle:?}: {message}"
            );
        }
        assert_eq!(dir_contents(dir.path()), before, "{name}: untouched");

        #[cfg(unix)]
        {
            assert!(remove_legacy_store(path_str).unwrap(), "{name}: removed");
            assert!(!path.exists(), "{name}: store gone");
            assert!(
                !Path::new(&format!("{path_str}.wal")).exists(),
                "{name}: WAL gone"
            );
        }
    }
}

const RAW_LOCK_PATH: &str = "COGNEE_TEST_LADYBUG_RAW_LOCK_PATH";

/// Not a test of its own: the child process of
/// [`a_refusable_store_another_process_holds_is_reported_in_use`]. It takes
/// the whole-file `fcntl` write lock lbug takes on an open store, as a live
/// lbug 0.12-0.17 writer would, prints `LOCKED`, and holds it until its stdin
/// closes.
#[cfg(unix)]
#[tokio::test]
#[ignore = "child process of a_refusable_store_another_process_holds_is_reported_in_use"]
#[allow(
    clippy::disallowed_methods,
    reason = "test-only: the parent test passes the store path to its child process"
)]
async fn raw_lock_holder_child() {
    use std::os::fd::AsRawFd;
    let Ok(path) = std::env::var(RAW_LOCK_PATH) else {
        return;
    };
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&path)
        .unwrap();
    // SAFETY: an all-zero `flock` is a valid value of this plain C struct.
    let mut lock: libc::flock = unsafe { std::mem::zeroed() };
    lock.l_type = libc::F_WRLCK as _;
    lock.l_whence = libc::SEEK_SET as _;
    // SAFETY: `file` is open for the call and `lock` is initialised.
    let rc = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETLK, &lock) };
    assert_eq!(rc, 0, "could not lock {path}");
    println!("LOCKED");
    let mut sink = String::new();
    std::io::Read::read_to_string(&mut std::io::stdin(), &mut sink).unwrap();
    drop(file);
}

/// A store that would be refused for its WAL, but another process holds its
/// file lock: the WAL is a live writer's, not one left behind, so the error
/// says the store is in use and gives no advice to delete the WAL.
#[cfg(unix)]
#[tokio::test]
async fn a_refusable_store_another_process_holds_is_reported_in_use() {
    use std::io::BufRead;
    use std::process::{Command, Stdio};

    let (dir, path) = copy_fixture_with_wal(PENDING_WAL_FIXTURES[0], ".wal");
    let path_str = path.to_str().unwrap();
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "raw_lock_holder_child",
            "--ignored",
            "--nocapture",
        ])
        .env(RAW_LOCK_PATH, path_str)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdout = std::io::BufReader::new(child.stdout.take().unwrap());
    let mut line = String::new();
    while stdout.read_line(&mut line).unwrap() > 0 && !line.contains("LOCKED") {
        line.clear();
    }
    assert!(line.contains("LOCKED"), "the child never locked the store");
    let before = dir_contents(dir.path());

    let result = LadybugAdapter::new(path_str).await;

    drop(child.stdin.take());
    let mut rest = String::new();
    std::io::Read::read_to_string(&mut stdout, &mut rest).unwrap();
    assert!(child.wait().unwrap().success(), "child failed: {rest}");

    let err = match result {
        Ok(_) => panic!("a store another process holds must not open"),
        Err(e) => e,
    };
    let message = err.to_string();
    assert!(message.contains("in use by another process"), "{message}");
    for wrong in ["delete", "never checkpointed", "cognify"] {
        assert!(
            !message.contains(wrong),
            "a live writer's store must not carry {wrong:?}: {message}"
        );
    }
    assert_eq!(dir_contents(dir.path()), before, "untouched");

    // Once the writer is gone, the same store is refused for its WAL.
    let err = match LadybugAdapter::new(path_str).await {
        Ok(_) => panic!("the store must still be refused for its WAL"),
        Err(e) => e,
    };
    assert!(err.to_string().contains("refused before opening"), "{err}");
}
