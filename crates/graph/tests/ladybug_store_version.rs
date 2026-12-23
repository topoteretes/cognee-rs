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
//! The adapter therefore refuses a store lbug 0.12-0.14 wrote before the
//! engine opens it, unless `allow_unsafe_legacy_store` is set: storage version
//! 40 without the header-format byte 0x02 lbug 0.15+ writes at offset 44.
//! Stores lbug 0.15 and 0.16 wrote are version 40 too, carry the byte and the
//! `graphs` set, and open normally. Fixtures, 16 KiB each:
//!
//! - `lbug-0.14.1-clean.lbug`: lbug 0.14.1, a fresh process, tail zeroed.
//! - `lbug-0.14.1-stale-catalog-tail.lbug`: lbug 0.14.1, left at
//!   `/tmp/smoke-graph` by the C API config smoke test; its catalog page ends
//!   in stale SQLite schema text from the same process.
//! - `lbug-0.15.3-clean.lbug`: the `ladybug==0.15.3` Python wheel; also
//!   version 40, and a correct `graphs` set.
//!
//! "clean" refers to the catalog tail only (what decides whether 0.23 can
//! read the store). The 0.15.3 file also carries about 1 KiB of stale writer
//! memory on page 0, heap pointers and hashes with no paths or names, which
//! no reader looks at.
//!
//! All three carry the pre-0.23 adapter schema. No 0.14 or 0.15 writer can be
//! linked here (the workspace pins lbug 0.23.0 exactly), so they are
//! checked-in files rather than generated.
#![cfg(feature = "ladybug")]

use std::path::{Path, PathBuf};

use cognee_graph::{
    GraphDBError, GraphDBTrait, LADYBUG_SIDECAR_SUFFIXES, LBUG_STORAGE_VERSION, LadybugAdapter,
    LadybugOpenOptions, is_lbug_014_store, read_store_header_format, read_store_storage_version,
    remove_legacy_store,
};

/// Options that open an lbug 0.14 store instead of refusing it.
const UNSAFE: LadybugOpenOptions = LadybugOpenOptions {
    max_db_size: cognee_graph::DEFAULT_MAX_DB_SIZE,
    allow_unsafe_legacy_store: true,
};

/// The fixtures lbug 0.14.1 wrote: version 40 without the 0.15+ marker.
const LBUG_014_FIXTURES: [&str; 2] = [
    "lbug-0.14.1-clean.lbug",
    "lbug-0.14.1-stale-catalog-tail.lbug",
];

/// Offset of the header-format byte lbug 0.15+ writes (0x02).
const HEADER_FORMAT_OFFSET: usize = 44;

/// Storage version lbug 0.12–0.16 stamp, 0.14.1 included.
const STORAGE_VERSION_0_14: u64 = 40;

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/ladybug")
        .join(name)
}

/// Copy a fixture into a fresh temp dir, so a test never writes the original.
/// [`copy_fixture`] with the header-format byte at offset 44 set to `byte`.
fn copy_fixture_with_header_format(name: &str, byte: u8) -> (tempfile::TempDir, PathBuf) {
    let (dir, path) = copy_fixture(name);
    let mut bytes = std::fs::read(&path).unwrap();
    bytes[HEADER_FORMAT_OFFSET] = byte;
    std::fs::write(&path, bytes).unwrap();
    (dir, path)
}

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

    // The header-format byte: written by 0.15+, absent (usually 0) in 0.14.
    assert_eq!(
        read_store_header_format(&fixture("lbug-0.15.3-clean.lbug")),
        Some(2)
    );
    for name in LBUG_014_FIXTURES {
        assert_eq!(read_store_header_format(&fixture(name)), Some(0), "{name}");
        assert!(is_lbug_014_store(&fixture(name)), "{name}");
    }
    assert!(!is_lbug_014_store(&fixture("lbug-0.15.3-clean.lbug")));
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
async fn every_lbug_014_store_is_refused_before_the_engine_opens_it() {
    // The two 0.14.1 fixtures, and the clean one with a junk byte other than
    // 0x02 at offset 44, as 4 of 318 real 0.14 stores carried.
    let cases = [
        (LBUG_014_FIXTURES[0], None),
        (LBUG_014_FIXTURES[1], None),
        (LBUG_014_FIXTURES[0], Some(0x23)),
    ];
    for (name, patch) in cases {
        let (dir, path) = match patch {
            None => copy_fixture(name),
            Some(byte) => copy_fixture_with_header_format(name, byte),
        };
        let name = format!("{name} (byte 44 = {patch:?})");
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
                Ok(_) => panic!("{name}: an lbug 0.14 store must be refused by default"),
                Err(e) => e,
            };
            let GraphDBError::InitializationError(message) = &err else {
                panic!("{name}: expected InitializationError, got {err:?}");
            };
            for needle in [
                "has storage version 40",
                "without the lbug 0.15+ header marker",
                "refused before opening",
                "the store was not modified",
                "sidecar next to it",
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
        // The claim's lock file is the adapter's, taken before the check.
        assert_eq!(
            dir_entries(dir.path()),
            vec!["graph".to_string(), "graph.cognee-lock".to_string()],
            "{name}: the engine must not have created a .wal, .lock or other sidecar"
        );
    }
}

#[tokio::test]
async fn a_0_15_store_opens_without_the_override_and_is_upgraded() {
    // Version 40 too, but lbug 0.15+ wrote it: the header marker and the
    // `graphs` set are there (so are Python cognee v1.0.4-v1.4.x stores).
    let (_dir, path) = copy_fixture("lbug-0.15.3-clean.lbug");
    assert_eq!(
        read_store_storage_version(&path),
        Some(STORAGE_VERSION_0_14)
    );
    let adapter = LadybugAdapter::new(path.to_str().unwrap()).await.unwrap();
    adapter.initialize().await.unwrap();
    assert!(adapter.is_empty().await.unwrap());
    adapter.close().await.unwrap();
    assert_eq!(
        read_store_storage_version(&path),
        Some(LBUG_STORAGE_VERSION)
    );
}

#[tokio::test]
async fn a_0_14_store_whose_junk_byte_is_0x02_falls_back_to_the_engine_error() {
    // The accepted residual risk: 0.14 leaves byte 44 uninitialised, so it can
    // be 0x02 by chance (0 of 318 real 0.14 stores). The pre-check then lets
    // the store through, and a stale-tail store fails in the engine with the
    // round-1 error, the store untouched.
    let (_dir, path) = copy_fixture_with_header_format("lbug-0.14.1-stale-catalog-tail.lbug", 0x02);
    let before = std::fs::read(&path).unwrap();
    assert!(!is_lbug_014_store(&path));
    let err = match LadybugAdapter::new(path.to_str().unwrap()).await {
        Ok(_) => panic!("lbug 0.23 cannot read the stale-tail store"),
        Err(e) => e,
    };
    let message = err.to_string();
    for needle in [
        "Failed to create database",
        "has storage version 40",
        "not modified",
        "sidecar next to it",
        "run cognify again",
    ] {
        assert!(message.contains(needle), "missing {needle:?}: {message}");
    }
    assert!(!message.contains("refused before opening"), "{message}");
    assert_eq!(std::fs::read(&path).unwrap(), before);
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
        "sidecar next to it",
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
    let adapter = LadybugAdapter::with_options(&path, UNSAFE).await.unwrap();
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

    // With the override, so the legacy-store check cannot be what refuses
    // it: the store's lock file, which the child holds through its adapter,
    // refuses the open before the engine is reached.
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
    // The store's lock file refuses it before the engine (and its version
    // check) is reached.
    let GraphDBError::StoreInUse(in_use) = &err else {
        panic!("expected StoreInUse, got {err:?}");
    };
    assert_eq!(
        in_use.reason(),
        cognee_utils::InUseReason::HeldByAnotherProcess
    );
    let message = err.to_string();
    eprintln!("open error: {message}");
    assert!(message.contains("held by another process"), "{message}");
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
    // Not bare "older": macOS temp paths run through `/var/folders`.
    for wrong in ["older Ladybug", "delete", "lbug 0.14"] {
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

#[tokio::test]
async fn remove_legacy_store_deletes_only_an_lbug_014_store_nobody_holds() {
    // A 0.15 store is not removed.
    let (_d, path15) = copy_fixture("lbug-0.15.3-clean.lbug");
    assert!(!remove_legacy_store(path15.to_str().unwrap()).unwrap());
    assert!(path15.exists());

    // A refused store and its sidecars go; the path then opens fresh at 53.
    for name in LBUG_014_FIXTURES {
        let (dir, path) = copy_fixture(name);
        let path_str = path.to_str().unwrap();
        for suffix in LADYBUG_SIDECAR_SUFFIXES {
            std::fs::write(format!("{path_str}{suffix}"), b"x").unwrap();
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
        assert!(!remove_legacy_store(path_str).unwrap(), "{name}: v53 kept");
        assert!(path.exists());
    }

    // Nothing there: nothing to do.
    let dir = tempfile::tempdir().unwrap();
    assert!(!remove_legacy_store(dir.path().join("none").to_str().unwrap()).unwrap());

    // A version-40 store this process holds open (the override) is left to
    // its engine.
    let (_dir, path) = copy_fixture("lbug-0.14.1-clean.lbug");
    let path_str = path.to_str().unwrap();
    // The header is read before the open: never on a store open here.
    assert_eq!(
        read_store_storage_version(&path),
        Some(STORAGE_VERSION_0_14)
    );
    let held = LadybugAdapter::with_options(path_str, UNSAFE)
        .await
        .unwrap();
    assert!(!remove_legacy_store(path_str).unwrap());
    held.close().await.unwrap();
    assert!(path.exists(), "left to its engine");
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
    match LadybugAdapter::with_options(&path, UNSAFE).await {
        Ok(adapter) => {
            println!("PROBE:OPENED");
            adapter.close().await.unwrap();
        }
        Err(e) if is_locked_out(&e) => println!("PROBE:LOCKED_OUT"),
        Err(e) => println!("PROBE:OTHER {e}"),
    }
}

#[cfg(unix)]
/// Another process holds the store: its `.cognee-lock` (the claim, which
/// refuses first) or lbug's own file lock.
fn is_locked_out(error: &GraphDBError) -> bool {
    match error {
        GraphDBError::StoreInUse(in_use) => {
            in_use.reason() == cognee_utils::InUseReason::HeldByAnotherProcess
        }
        other => other.to_string().contains("Could not set lock"),
    }
}

#[cfg(unix)]
/// Whether another process can open the store at `path`: `PROBE:OPENED`,
/// `PROBE:LOCKED_OUT` (its lock file or lbug's file lock is held), or
/// `PROBE:OTHER …`.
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
    // A healthy store this process has open: removal must not open and close
    // a descriptor on it, or POSIX drops lbug's fcntl lock and a second
    // process could open the store next to ours.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("graph");
    let adapter = LadybugAdapter::new(path.to_str().unwrap()).await.unwrap();
    adapter.initialize().await.unwrap();
    assert_eq!(probe_from_another_process(&path), "PROBE:LOCKED_OUT");

    assert!(!remove_legacy_store(path.to_str().unwrap()).unwrap());
    assert_eq!(
        probe_from_another_process(&path),
        "PROBE:LOCKED_OUT",
        "the lock must survive remove_legacy_store"
    );

    // The same for an lbug 0.14 store opened here with the override.
    adapter.close().await.unwrap();
    let (_d, path14) = copy_fixture("lbug-0.14.1-clean.lbug");
    let held = LadybugAdapter::with_options(path14.to_str().unwrap(), UNSAFE)
        .await
        .unwrap();
    assert!(!remove_legacy_store(path14.to_str().unwrap()).unwrap());
    assert_eq!(probe_from_another_process(&path14), "PROBE:LOCKED_OUT");
    held.close().await.unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn remove_legacy_store_leaves_a_store_another_process_holds() {
    use std::io::BufRead;
    use std::process::{Command, Stdio};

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
    let mut line = String::new();
    while stdout.read_line(&mut line).unwrap() > 0 && !line.contains("LOCKED") {
        line.clear();
    }
    assert!(line.contains("LOCKED"), "the child never opened the store");
    let before = std::fs::read(&path).unwrap();

    let result = remove_legacy_store(path_str);
    // Compared while the child still holds the store: on close its 0.23
    // engine checkpoints and rewrites the header.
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
async fn remove_legacy_store_refuses_a_symlinked_0_14_store() {
    let (dir, target) = copy_fixture("lbug-0.14.1-clean.lbug");
    let link = dir.path().join("link");
    std::os::unix::fs::symlink(&target, &link).unwrap();
    let err = remove_legacy_store(link.to_str().unwrap()).expect_err("a link is refused");
    assert!(err.to_string().contains("symbolic link"), "{err}");
    assert!(link.exists() && target.exists(), "nothing deleted");

    // A link to a current store is simply not an lbug 0.14 store.
    let fresh = dir.path().join("fresh");
    let adapter = LadybugAdapter::new(fresh.to_str().unwrap()).await.unwrap();
    adapter.close().await.unwrap();
    let link53 = dir.path().join("link53");
    std::os::unix::fs::symlink(&fresh, &link53).unwrap();
    assert!(!remove_legacy_store(link53.to_str().unwrap()).unwrap());
    assert!(link53.exists() && fresh.exists());
}

#[cfg(unix)]
#[tokio::test]
async fn remove_legacy_store_leaves_a_read_only_0_14_store() {
    use std::os::unix::fs::PermissionsExt;
    let (_dir, path) = copy_fixture("lbug-0.14.1-clean.lbug");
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
/// A `.wal` another lbug 0.23 database wrote: the WAL of a store at a
/// different path, copied while its writes were still un-checkpointed.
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
    // The sidecars go before the store is touched: when one cannot be
    // removed, the 0.14 store keeps its header, so the rerun recognises it
    // again (an earlier, unreleased build truncated first, and a rerun saw an
    // empty file, returned Ok(false) and left the 0.14 sidecars for good).
    for name in LBUG_014_FIXTURES {
        let (dir, path) = copy_fixture(name);
        let path_str = path.to_str().unwrap();
        let bytes = std::fs::read(&path).unwrap();
        for suffix in LADYBUG_SIDECAR_SUFFIXES {
            std::fs::write(format!("{path_str}{suffix}"), b"x").unwrap();
        }
        // A non-empty directory where `.shadow` should be: unlink fails.
        let shadow = PathBuf::from(format!("{path_str}.shadow"));
        std::fs::remove_file(&shadow).unwrap();
        std::fs::create_dir(&shadow).unwrap();
        std::fs::write(shadow.join("blocker"), b"x").unwrap();

        let err = remove_legacy_store(path_str).expect_err("the sidecar cannot be removed");
        assert!(err.to_string().contains(".shadow"), "{name}: {err}");
        assert_eq!(
            std::fs::read(&path).unwrap(),
            bytes,
            "{name}: the store is untouched until every sidecar is gone"
        );
        assert!(is_lbug_014_store(&path), "{name}");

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
    // What the earlier truncate-first order left when a sidecar removal
    // failed: an empty store next to the old sidecars. lbug 0.23 cannot open
    // it (it refuses a WAL another database wrote), so the removal treats it
    // as what is left of an lbug 0.14 store.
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
        panic!("lbug refuses a WAL another database wrote");
    };
    assert!(err.to_string().contains("does not match"), "{err}");

    // An empty file with no sidecars is not ours to remove: lbug initialises
    // it as a fresh store.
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
    // The claim resolved the link, so its lock file sits next to the target.
    assert_eq!(
        dir_entries(dir.path()),
        ["link", "link.wal", "target", "target.cognee-lock"]
    );
}
