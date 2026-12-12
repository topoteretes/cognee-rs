//! The sidecar files lbug writes next to a Ladybug store. Not behind the `ladybug`
//! feature: a crate that only deletes store files (the per-dataset handler in
//! `cognee-components`) needs the list without linking the engine.

/// Suffixes of every sidecar lbug 0.23.0 checks at open, or that cognee's use
/// of it can leave, next to a store at `<path>`, each appended to the store's
/// path as is (`<path>.wal`, ...). Delete the
/// store and all of these together: `remove_legacy_store` (with the `ladybug`
/// feature) and the per-dataset `LadybugDatasetHandler::delete_dataset` in
/// `cognee-components` both use this list. The engine pinned since SDK-1694 F5 (LadybugDB `main`, storage
/// version 54) has the same set.
///
/// From lbug 0.23.0's `src/include/storage/storage_utils.h` (with the
/// suffixes in `src/include/common/constants.h`):
/// - `.wal`: the active write-ahead log (`getWALFilePath`);
/// - `.wal.checkpoint`: the WAL a checkpoint froze (`getCheckpointWALFilePath`);
/// - `.shadow`: the pages a checkpoint stages (`getShadowFilePath`);
/// - `.pinned.tmp`: the pinned-checkpoint marker (`getPinnedCheckpointMarkerPath`);
/// - `.tmp`: a temporary file (`getTmpFilePath`);
/// - `.checkpoint.intent.lock` / `.checkpoint.apply.lock`: checkpoint lock
///   files, created on demand when a checkpoint starts
///   (`getCheckpointIntentLockFilePath` / `getCheckpointApplyLockFilePath`;
///   `src/storage/storage_manager.cpp`).
///
/// Why a stale one matters: lbug 0.23 checks a `.wal` (or `.wal.checkpoint`)
/// whose header it can read against the store's database id, and refuses to
/// open a store next to one another database wrote ("Database ID for
/// temporary file '<path>.wal' does not match the current database"), so a
/// fresh store at the same path cannot be opened until it is deleted. A WAL
/// with no readable header (torn) is dropped, a `.shadow` with no WAL to
/// replay is deleted (unless it is a 0.23 checkpoint bundle naming another
/// database, which is refused too), and the `.tmp` and lock files are
/// removed by the engine (measured against lbug 0.23.0: none of those
/// survived an open and close of a fresh store next to them).
///
/// Not listed: `<path>.pk_validator.<N>.tmp`, the spill file of a
/// primary-key check during a `COPY` into a table without an index
/// (`src/processor/operator/persistent/node_batch_insert.cpp`). cognee never
/// runs such a `COPY`, and lbug never reads one back at open; a deletion by
/// hand covers it with the `<path>.*` glob.
///
/// lbug's named subgraphs (`<stem>.<graph><ext>`, `getGraphPath`) are whole
/// stores of their own, not sidecars, and cognee does not create them.
pub const LADYBUG_SIDECAR_SUFFIXES: [&str; 7] = [
    ".wal",
    ".wal.checkpoint",
    ".shadow",
    ".pinned.tmp",
    ".tmp",
    ".checkpoint.intent.lock",
    ".checkpoint.apply.lock",
];
