//!
//! Implementation of GraphDBTrait using Ladybug (lbug) embedded graph database.

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use cognee_utils::redact::redact;
use cognee_utils::store_claim::StoreClaim;
use cognee_utils::tracing_keys::{COGNEE_DB_QUERY, COGNEE_DB_ROW_COUNT};
use lbug::{Connection, Database, SystemConfig, Value as LbugValue};
use serde_json::{Value, json};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, RwLock, TryLockError};
use tokio::sync::Mutex;
use tracing::{Span, instrument};

/// Default max database size: 1 GiB.
///
/// Kuzu's built-in default is 8 TiB, which it reserves via a sparse mmap on
/// startup. Many container runtimes (including GitHub Actions runners) cap the
/// process address space well below 8 TiB, causing initialization to fail.
/// 1 GiB is sufficient for typical knowledge-graph workloads and works in all
/// CI environments. Raise it with [`LadybugConfig::max_db_size`] for larger
/// graphs.
pub const DEFAULT_MAX_DB_SIZE: u64 = 1024 * 1024 * 1024;

/// The on-disk storage version the linked Ladybug engine writes into a
/// store's header: 54, from upstream
/// <https://github.com/LadybugDB/ladybug/pull/1722> (lbug 0.23 wrote 53).
/// Keep it in step with the engine pin (`.cargo/config.toml`); the
/// `ladybug_store_version` test checks it against
/// `lbug::get_storage_version()`.
pub const LBUG_STORAGE_VERSION: u64 = 54;

/// The storage version lbug 0.12 through 0.16 stamp, lbug 0.14.1 included:
/// the cognee-rs releases before the lbug 0.23 upgrade wrote it.
const STORAGE_VERSION_LBUG_0_14: u64 = 40;

/// The storage version lbug 0.17.0 and 0.17.1 stamp (lbug 0.23.0
/// `storage_version_info.h`). Like 40, its WAL records carry no length (that
/// came with lbug 0.18), so the linked engine cannot replay its WAL either.
const STORAGE_VERSION_LBUG_0_17: u64 = 41;

/// Whether a store at storage `version` was written by an lbug older than
/// 0.18 (storage version 40 or 41), whose WAL the linked engine drops instead
/// of replaying (see `refuse_pre_0_18_wal`).
fn is_pre_0_18_version(version: Option<u64>) -> bool {
    matches!(
        version,
        Some(STORAGE_VERSION_LBUG_0_14 | STORAGE_VERSION_LBUG_0_17)
    )
}

/// Where the notes for stores written by lbug 0.14 live. A web link, not a
/// repository path, so wheel and npm users can follow it.
const LBUG_014_STORES_DOC: &str = "https://github.com/topoteretes/cognee-rs/blob/main/\
docs/build/lbug-rebuilds.md#stores-written-by-lbug-014";

/// Whether lbug treats `db_path` as an in-memory database (nothing on disk).
fn is_in_memory(db_path: &str) -> bool {
    db_path.is_empty() || db_path == ":memory:"
}

/// The path lbug will open for `db_path`, with a leading `~` expanded.
///
/// lbug's `StorageUtils::expandPath` replaces a leading `~` with the home
/// directory (`$HOME`, `%USERPROFILE%` on Windows) followed by the rest of the
/// path verbatim, so `~/g` and also `~g` expand; nothing else is rewritten
/// before it normalizes. The adapter expands it first and hands the result to
/// the store claim, the header check and the engine alike, so all three see
/// one file and lbug has nothing left to expand. The home directory comes
/// from `dirs::home_dir`, as elsewhere in cognee; it agrees with lbug's while
/// `HOME` is set, and may differ when it is not (`dirs` then asks the
/// password database). Either way the one resolved path is what all three use.
///
/// # Errors
/// [`GraphDBError::InitializationError`] when the path starts with `~` and no
/// home directory is known.
pub fn resolve_store_path(db_path: &str) -> GraphDBResult<String> {
    if is_in_memory(db_path) {
        return Ok(db_path.to_string());
    }
    let Some(rest) = db_path.strip_prefix('~') else {
        return Ok(db_path.to_string());
    };
    let home = dirs::home_dir().ok_or_else(|| {
        GraphDBError::InitializationError(format!(
            "cannot expand `~` in the graph store path {db_path}: no home directory is \
             known; use an absolute path"
        ))
    })?;
    Ok(format!("{}{rest}", home.display()))
}

/// Offset of the header-format byte in a Ladybug store's header: magic (4),
/// storage version (8), catalog page range (4 + 4), metadata page range
/// (4 + 4), database id (16).
const HEADER_FORMAT_OFFSET: usize = 44;

/// How many leading bytes the header checks read.
const HEADER_PREFIX_LEN: usize = HEADER_FORMAT_OFFSET + 1;

/// The header-format value lbug 0.15 and later write at
/// [`HEADER_FORMAT_OFFSET`]: lbug 0.23.0 `src/storage/database_header.cpp`,
/// `HEADER_FORMAT_VERSION_WITH_DATAFILE_NUM_PAGES = 2`, written by
/// `DatabaseHeader::serialize` after the database id and read back by
/// `DatabaseHeader::deserialize`. lbug 0.14.1's `DatabaseHeader::serialize`
/// ends at the database id ("Old format (e.g. lbug-0.14.1) ends here", the
/// 0.23 reader notes), so the byte there is whatever the page held. Stores
/// written by the `ladybug` 0.15.3 wheel carry it.
const HEADER_FORMAT_LBUG_0_15: u8 = 2;

/// Up to [`HEADER_PREFIX_LEN`] bytes from the start of `file`.
fn read_header_prefix(file: &mut std::fs::File) -> std::io::Result<Vec<u8>> {
    use std::io::{Read, Seek};
    file.seek(std::io::SeekFrom::Start(0))?;
    let mut prefix = Vec::with_capacity(HEADER_PREFIX_LEN);
    file.take(HEADER_PREFIX_LEN as u64)
        .read_to_end(&mut prefix)?;
    Ok(prefix)
}

/// [`read_header_prefix`] of the file at `path`; `None` if it cannot be
/// opened or read. Opens and closes a descriptor: see the hazard on
/// [`read_store_storage_version`].
fn read_header_prefix_at(path: &std::path::Path) -> Option<Vec<u8>> {
    let mut file = std::fs::File::open(path).ok()?;
    read_header_prefix(&mut file).ok()
}

/// The storage version in a header prefix, if it is a Ladybug header.
fn header_storage_version(prefix: &[u8]) -> Option<u64> {
    if prefix.len() < 12 || &prefix[..4] != b"LBUG" {
        return None;
    }
    let mut version = [0u8; 8];
    version.copy_from_slice(&prefix[4..12]);
    Some(u64::from_le_bytes(version))
}

/// The header-format byte in a header prefix, if it reaches that far.
fn header_format(prefix: &[u8]) -> Option<u8> {
    if prefix.len() < HEADER_PREFIX_LEN || &prefix[..4] != b"LBUG" {
        return None;
    }
    Some(prefix[HEADER_FORMAT_OFFSET])
}

/// [`is_lbug_014_store`] on a header prefix.
fn header_is_lbug_014(prefix: &[u8]) -> bool {
    header_storage_version(prefix) == Some(STORAGE_VERSION_LBUG_0_14)
        && header_format(prefix) != Some(HEADER_FORMAT_LBUG_0_15)
}

/// Read the header-format byte (offset 44) of the Ladybug store at `path`,
/// written by lbug 0.15 and later (see `HEADER_FORMAT_LBUG_0_15`). `None`
/// when the file cannot be read that far or is not a Ladybug store. A store
/// written by lbug 0.12-0.14 has no such field: the byte is uninitialised,
/// usually 0.
///
/// Never call it on a store this process has open: see
/// [`read_store_storage_version`].
pub fn read_store_header_format(path: &std::path::Path) -> Option<u8> {
    header_format(&read_header_prefix_at(path)?)
}

/// Whether the header of the store at `path` says lbug 0.12-0.14 wrote it:
/// storage version 40 without the 0.15+ header-format byte. A version-40
/// store too short to have byte 44 counts as one. 0.15 and 0.16 also stamp
/// 40 but write the byte, and the `graphs` catalog set.
///
/// The linked engine reads exactly this to decide whether a version-40
/// catalog has a `graphs` set (upstream
/// <https://github.com/LadybugDB/ladybug/pull/1743>, `hasGraphCatalogSet`),
/// so such a store opens and is upgraded in place. The adapter no longer
/// refuses it; this is informational. The header is a best effort in two
/// cases, both of which then fail in the engine with the residual error of
/// `open_error`: a 0.14 store whose uninitialised byte 44 happens to be 0x02
/// (0 of 318 real 0.14 stores measured), and a 0.14 store lbug 0.15/0.16
/// opened and checkpointed without a catalog change, which rewrote the header
/// with the byte and kept the old catalog.
///
/// Never call it on a store this process has open: see
/// [`read_store_storage_version`].
pub fn is_lbug_014_store(path: &std::path::Path) -> bool {
    read_header_prefix_at(path).is_some_and(|prefix| header_is_lbug_014(&prefix))
}

/// Read the storage version from the header of the Ladybug store at `path`.
///
/// A store begins with the magic bytes `LBUG` and then its storage version as
/// a little-endian `u64` (lbug `DatabaseHeader::serialize`). `None` when the
/// path holds no such header: it does not exist yet, is not a regular file, is
/// too short, or is not a Ladybug store.
///
/// **Never call it on a store this process has open** (a live
/// [`LadybugAdapter`]): it opens and closes a descriptor on the file, and
/// POSIX then drops every `fcntl` lock this process holds on it, including
/// lbug's, so another process could open the store next to ours. The adapter
/// only reads a header while it holds the path's [`StoreClaim`] and after a
/// failed `Database::new`, when the store is not open here.
pub fn read_store_storage_version(path: &std::path::Path) -> Option<u64> {
    header_storage_version(&read_header_prefix_at(path)?)
}

/// Whether an engine error is a failure to read the store's catalog: the
/// engine's bounded deserializer (`Runtime exception: Corrupted data: read a
/// length of … at offset …, but only … bytes remain.`) or its catalog-entry
/// switch (`Runtime exception: Corrupted catalog: unknown catalog entry type
/// N.`). Only these say something about the store's format; a buffer-manager
/// limit, an I/O error or a checkpoint in progress says nothing about it.
fn is_catalog_read_error(engine_error: &str) -> bool {
    engine_error.contains("Corrupted data:") || engine_error.contains("Corrupted catalog:")
}

/// Turn an engine error from opening `db_path` into the adapter's error, and
/// say what to do when the store's header explains it.
///
/// The linked engine opens every storage version from 40 to
/// [`LBUG_STORAGE_VERSION`] and upgrades it in place, stores lbug 0.12-0.14
/// wrote included: it skips the `graphs` catalog set 0.14 never wrote when
/// the header lacks the 0.15+ format byte (upstream
/// <https://github.com/LadybugDB/ladybug/pull/1743>), bounds every length it
/// reads by the bytes that are left, so a bad one is an exception and not an
/// unbounded allocation, and zeroes the pages it writes
/// (<https://github.com/LadybugDB/ladybug/pull/1744>).
///
/// What still fails is a version-40 store whose header carries the format
/// byte but whose catalog has no `graphs` set (the two cases on
/// [`is_lbug_014_store`]): the engine parses the bytes after the catalog as
/// that set and, unless they happen to parse, throws while reading the
/// catalog (`Corrupted data: …` or `Corrupted catalog: …`, see
/// [`is_catalog_read_error`]), before writing anything.
///
/// The guidance is only added when the header and the engine's text together
/// can explain the failure:
/// - a version above [`LBUG_STORAGE_VERSION`] was written by a newer Ladybug,
///   which no rebuild of this build fixes; said whatever the engine's text
///   (an `IO exception` aside);
/// - a catalog-read failure of a version-40 store with the format byte gets
///   the residual explanation, the statement that the store was not
///   modified, and the rebuild advice;
/// - a catalog-read failure of any other version below the current one gets
///   the rebuild advice, without claims about the cause or the file;
/// - everything else, an engine `IO exception` (the file lock another process
///   holds, a permission error, ...), a `Buffer manager exception` (a
///   `graph.ladybug.max_db_size` too small) or a checkpoint in progress among
///   them, is about the file or the configuration, not the format, and is
///   passed through untouched whatever the version.
fn open_error(db_path: &str, engine_error: impl std::fmt::Display) -> GraphDBError {
    let engine_error = engine_error.to_string();
    let base = format!("Failed to create database: {engine_error}");
    if engine_error.contains("IO exception") {
        return GraphDBError::InitializationError(base);
    }
    let current = LBUG_STORAGE_VERSION;
    let catalog_read = is_catalog_read_error(&engine_error);
    let rebuild = format!(
        "Rebuild the graph: delete {db_path} and every {db_path}.* sidecar next to it \
         ({db_path}.wal, .wal.checkpoint, .shadow, ...) and run cognify again on its \
         datasets. See {LBUG_014_STORES_DOC}"
    );
    // The engine's own text often ends in a period; one is enough.
    let lead = base.trim_end_matches('.');
    let path = std::path::Path::new(db_path);
    let message = match read_header_prefix_at(path) {
        Some(prefix) => match header_storage_version(&prefix) {
            Some(version) if version > current => format!(
                "{lead}. The graph store at {db_path} has storage version {version}, \
                 written by a newer Ladybug than this build's (storage version \
                 {current}). Upgrade cognee, or open the store with a build that links a \
                 Ladybug that writes storage version {version}."
            ),
            _ if !catalog_read => base,
            Some(STORAGE_VERSION_LBUG_0_14)
                if header_format(&prefix) == Some(HEADER_FORMAT_LBUG_0_15) =>
            {
                format!(
                    "{lead}. The graph store at {db_path} has storage version \
                     {STORAGE_VERSION_LBUG_0_14} with the lbug 0.15+ header marker, but the \
                     engine could not read its catalog as an lbug 0.15+ catalog. This is what \
                     an lbug 0.14 store (cognee-rs releases before the Ladybug 0.23 upgrade \
                     wrote them) looks like when lbug 0.15 or 0.16 opened and checkpointed \
                     it, which rewrote the header and kept the old catalog, or when lbug \
                     0.14 left that uninitialised header byte at the marker's value by \
                     chance. This build (storage version {current}) opens and upgrades \
                     other lbug 0.14 stores in place, but cannot tell this one from an lbug \
                     0.15+ store. The engine failed while reading the store's catalog, \
                     before writing anything, so the store was not modified. {rebuild}"
                )
            }
            Some(version) if version < current => format!(
                "{lead}. The graph store at {db_path} has storage version {version}, \
                 written by an older Ladybug than this build's (storage version \
                 {current}), and the engine could not read its catalog. If cognee wrote \
                 it, {}",
                rebuild.replacen("Rebuild", "rebuild", 1)
            ),
            _ => base,
        },
        None => base,
    };
    GraphDBError::InitializationError(message)
}

/// The sidecars that can hold commits not yet checkpointed into the store:
/// the active WAL and the WAL a checkpoint froze.
const WAL_SIDECAR_SUFFIXES: [&str; 2] = [".wal", ".wal.checkpoint"];

/// Offset of the checksum flag in a WAL header, after the 16-byte database
/// id (`WAL::writeHeader`: `FileDBIDUtils::writeDatabaseID`, then
/// `enableChecksums` as one byte).
const WAL_CHECKSUM_FLAG_OFFSET: usize = 16;

/// The checksum (`u64`) the engine's `ChecksumWriter` appends to every entry,
/// the header included, when checksums are on (the default).
const WAL_CHECKSUM_LEN: usize = 8;

/// WAL record types a WAL file of lbug 0.18+ starts with (lbug
/// `WALRecordType`): every commit is flushed from a local WAL that begins
/// with `BEGIN_TRANSACTION_RECORD`, and a checkpoint writes a lone
/// `CHECKPOINT_RECORD`.
const WAL_FIRST_RECORD_TYPES: [u8; 2] = [1, 254];

/// A bound on the first record's length in the lbug 0.18+ format (one
/// transaction's records stay far below 4 GiB). The `u64` a checksummed lbug
/// 0.12-0.17 WAL has there is above 2^60.
const WAL_MAX_FIRST_RECORD_LEN: u64 = 1 << 32;

/// How many leading bytes of a WAL [`wal_has_record_lengths`] reads: the
/// header with its checksum, the first record's length and its type byte.
const WAL_PREFIX_LEN: usize = WAL_CHECKSUM_FLAG_OFFSET + 1 + WAL_CHECKSUM_LEN + 8 + 1;

/// What the start of a WAL file says about whether the linked engine can
/// replay it.
#[derive(Debug, PartialEq, Eq)]
enum WalRecords {
    /// No complete record: nothing to replay or to lose.
    None,
    /// The first record is length-prefixed, the format lbug 0.18 introduced
    /// (`WALRecord::serializeWithLength`, upstream commit `21b4ad5cd`, "Store
    /// WAL record lengths") and the linked engine reads.
    WithLengths,
    /// Anything else, in practice the format lbug 0.12-0.17 wrote: each
    /// record starts with its type byte, so the checksummed first record of
    /// lbug 0.14.1-0.16.1 begins `01 08 9d e3 02 ...` where a length is
    /// expected.
    Other,
}

/// Classify a WAL file from its first [`WAL_PREFIX_LEN`] bytes (`prefix`) and
/// its size (`len`). The WAL header carries no writer or format version, so
/// the first record decides: in the 0.18+ format it is a little-endian `u64`
/// length below [`WAL_MAX_FIRST_RECORD_LEN`], then a type in
/// [`WAL_FIRST_RECORD_TYPES`]. A checksummed lbug 0.12-0.17 record reads as
/// a length above 2^60 there, so it never passes. Such a first record that
/// the file cuts short holds no commit ([`WalRecords::None`]). A WAL written
/// without checksums cannot be classified this way and counts as
/// [`WalRecords::Other`] as soon as it holds anything past its header.
fn wal_has_record_lengths(prefix: &[u8], len: u64) -> WalRecords {
    let Some(&flag) = prefix.get(WAL_CHECKSUM_FLAG_OFFSET) else {
        return WalRecords::None;
    };
    let checksum = match flag {
        // Without checksums nothing tells the formats apart: an lbug
        // 0.12-0.17 record stream (a type byte, then the next record's type
        // and payload) can read as a small length followed by a valid type.
        // Every engine cognee runs writes checksums, so a checksum-off WAL
        // holding any record next to a pre-0.18 header counts as one the
        // engine cannot replay; refusing it loses nothing.
        0 => {
            let header = (WAL_CHECKSUM_FLAG_OFFSET + 1) as u64;
            return if len > header {
                WalRecords::Other
            } else {
                WalRecords::None
            };
        }
        1 => WAL_CHECKSUM_LEN,
        _ => return WalRecords::Other,
    };
    let header = WAL_CHECKSUM_FLAG_OFFSET + 1 + checksum;
    // The smallest record: its length, its type, and the entry's checksum.
    if len < (header + 8 + 1 + checksum) as u64 {
        return WalRecords::None;
    }
    let (Some(length), Some(record_type)) = (
        prefix.get(header..header + 8),
        prefix.get(header + 8).copied(),
    ) else {
        return WalRecords::Other;
    };
    let mut bytes = [0u8; 8];
    bytes.copy_from_slice(length);
    let length = u64::from_le_bytes(bytes);
    if !(1..WAL_MAX_FIRST_RECORD_LEN).contains(&length)
        || !WAL_FIRST_RECORD_TYPES.contains(&record_type)
    {
        return WalRecords::Other;
    }
    if length + ((header + 8 + checksum) as u64) <= len {
        WalRecords::WithLengths
    } else {
        // A torn first record (power loss mid-write): no commit to replay.
        WalRecords::None
    }
}

/// The first WAL sidecar ([`WAL_SIDECAR_SUFFIXES`]) next to the store at
/// `db_path` whose records the linked engine cannot replay
/// ([`WalRecords::Other`]), with its size. Follows links, as the engine does.
/// An empty WAL, one without a complete record, and one in the 0.18+ format
/// are no reason to refuse: the engine replays the last in full, also next
/// to a version-40 header. A WAL that cannot be read counts as unreplayable.
fn unreplayable_wal(db_path: &str) -> Option<(String, u64)> {
    use std::io::Read;
    WAL_SIDECAR_SUFFIXES.iter().find_map(|suffix| {
        let wal = format!("{db_path}{suffix}");
        let len = std::fs::metadata(&wal).ok().filter(|m| m.is_file())?.len();
        if len == 0 {
            return None;
        }
        let mut prefix = Vec::with_capacity(WAL_PREFIX_LEN);
        let read = std::fs::File::open(&wal)
            .and_then(|file| file.take(WAL_PREFIX_LEN as u64).read_to_end(&mut prefix));
        let records = match read {
            Ok(_) => wal_has_record_lengths(&prefix, len),
            Err(_) => WalRecords::Other,
        };
        (records == WalRecords::Other).then_some((wal, len))
    })
}

/// Whether another process holds the store at `db_path` open, probed with
/// the non-blocking whole-file lock lbug itself takes
/// ([`try_lock_whole_file`]). A store refused for its WAL is checked first:
/// a live writer's WAL is not one "left by a process that did not close the
/// store", and advice to delete it would destroy that writer's commits.
///
/// Only for a path this process has claimed and not opened: the probe opens
/// and closes a descriptor on the file, which drops every POSIX lock this
/// process holds on it. `false` when the file cannot be opened read-write
/// (the refusal then stands), and always on non-POSIX platforms.
fn held_by_another_process(db_path: &str) -> bool {
    #[cfg(unix)]
    {
        let Ok(file) = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(db_path)
        else {
            return false;
        };
        matches!(try_lock_whole_file(&file), Ok(false))
    }
    #[cfg(not(unix))]
    {
        let _ = db_path;
        false
    }
}

/// The error for a store another process has open, found while deciding
/// whether to refuse it for its WAL ([`held_by_another_process`]).
fn store_in_use_elsewhere(db_path: &str) -> GraphDBError {
    GraphDBError::InitializationError(format!(
        "The graph store at {db_path} is in use by another process (it holds the \
         store's file lock). Close it there, then open it here"
    ))
}

/// The error for a storage-version-40 store (lbug 0.12-0.16) next to a WAL
/// the linked engine cannot replay ([`unreplayable_wal`]): `wal` holds `len`
/// bytes of commits the engine would drop. [`LadybugAdapter::with_options`]
/// refuses such a store before opening it.
///
/// The WAL header names no writer or format version, so the engine replays a
/// WAL by reading its records, and records lbug 0.12-0.17 wrote do not read
/// (0.18 put a length before every record): it opens the store without
/// error, drops every commit the WAL holds, deletes it, and rewrites the
/// store as the current version at its first checkpoint
/// (`throwOnWalReplayFailure` at its default does not stop it). lbug 0.14.1
/// itself replays the same WAL in full, and a version-47 or -53 store's WAL
/// replays in full on this engine. Measured with stores the
/// `real_ladybug==0.14.1` wheel wrote through the adapter's schema and a
/// killed process: 300 checkpointed nodes plus 50 in the WAL reopened with
/// 300; a store never checkpointed (everything in the WAL) reopened empty; a
/// `ladybug==0.16.1` store lost its WAL the same way (as it does under lbug
/// 0.23).
///
/// A WAL is only left behind by a process that did not close the store
/// (killed, crashed, or an Android app the system stopped in the
/// background): a clean close checkpoints it and deletes it. A version-40
/// header can also sit next to a WAL in the 0.18+ format, which is not
/// refused: lbug 0.18-0.23 (cognee-rs builds on lbug 0.23, Python cognee on
/// ladybug 0.23) keep an older store's header until their first checkpoint,
/// and a process killed inside the checkpoint this build runs at the open
/// ([`upgrade_version_40_header`]) leaves its WAL and `.shadow` before the
/// header is rewritten. The engine replays both.
fn refuse_pre_0_18_wal(db_path: &str, version: u64, wal: &str, len: u64) -> GraphDBError {
    let current = LBUG_STORAGE_VERSION;
    let writers = if version == STORAGE_VERSION_LBUG_0_17 {
        "written by lbug 0.17"
    } else {
        "written by lbug 0.12-0.16: cognee-rs releases before the Ladybug 0.23 upgrade, \
         or Python cognee v1.0.4-v1.4.x"
    };
    GraphDBError::InitializationError(format!(
        "The graph store at {db_path} has storage version {version} \
         ({writers}) and a write-ahead log {wal} ({len} bytes) whose \
         commits were never checkpointed into it: the process that wrote them did not \
         close the store. The log is not in the record format of lbug 0.18 and later, so \
         it was written by lbug 0.12-0.17, and this build's Ladybug engine (storage \
         version {current}) cannot replay a WAL in that format; it would open the store \
         without those commits, delete the log and upgrade the store, so the store was \
         refused before opening and nothing was modified. Either: (1) open and close the \
         store once with the build that wrote it (lbug 0.14 for a cognee-rs store; the \
         ladybug 0.15-0.17 that Python cognee used), which checkpoints the log into the \
         store, then open it here; (2) delete {db_path}.wal and {db_path}.wal.checkpoint \
         to accept losing those commits; or (3) rebuild the graph: delete {db_path} and \
         every {db_path}.* sidecar next to it and run cognify again on its datasets \
         (prune_system with the graph does that for the shared store). See \
         {LBUG_014_STORES_DOC}"
    ))
}

/// Checkpoint a store the engine has just opened at storage version 40, so
/// its header is rewritten to [`LBUG_STORAGE_VERSION`] before anything is
/// written, and the store no longer opens in lbug 0.12-0.16 from then on.
/// The upgrade is one-way either way: the first checkpoint used to do the
/// same, later. A process killed inside this checkpoint leaves the version-40
/// header next to the engine's WAL and `.shadow`; that WAL is in the 0.18+
/// format, so the next open lets it through and the engine completes the
/// checkpoint (see [`refuse_pre_0_18_wal`]).
///
/// # Errors
/// [`GraphDBError::InitializationError`] if the checkpoint fails.
fn upgrade_version_40_header(db: &Database, db_path: &str, version: u64) -> GraphDBResult<()> {
    let checkpoint = Connection::new(db).and_then(|conn| conn.query("CHECKPOINT").map(drop));
    checkpoint.map_err(|e| {
        GraphDBError::InitializationError(format!(
            "Opened the storage-version-{version} graph store at {db_path}, \
             but could not checkpoint it to upgrade it to storage version \
             {LBUG_STORAGE_VERSION}: {e}"
        ))
    })
}

/// Delete the Ladybug store at `db_path`, and its sidecar files, if and only
/// if [`LadybugAdapter::with_options`] refuses to open it: storage version 40
/// or 41 (lbug 0.12-0.17) next to a WAL in the lbug 0.12-0.17 format, whose
/// commits the linked engine would drop (see `refuse_pre_0_18_wal`). Also
/// removes what an interrupted removal left: an empty (0-byte) store that
/// still has sidecars next to it. Any other store, a version-40 one without
/// a WAL or with one the engine replays (lbug 0.18+, this engine's own)
/// included, opens, and is wiped through the engine instead.
///
/// For callers that are about to discard the graph anyway, such as
/// `prune_system`: a refused store cannot be opened to be wiped, and an
/// embedded or mobile app may have no other way to reach the file.
///
/// The order matters, because lbug locks the store with a POSIX `fcntl`
/// record lock, and POSIX drops every lock a process holds on a file as soon
/// as the process closes *any* descriptor to it:
/// 1. Claim the path ([`StoreClaim`]). If this process holds the store (a live
///    adapter), return `Ok(false)` without opening the file at all.
/// 2. Open the file read-write and take a non-blocking whole-file write lock,
///    the lock lbug itself takes (lbug 0.23.0
///    `src/common/file_system/local_file_system.cpp`: `F_WRLCK`, `l_start` 0,
///    `l_len` 0, `F_SETLK`). If another process holds it, fail with "in use by
///    another process" and delete nothing. Closing this descriptor later is
///    safe: after step 1 the store is not open anywhere in this process.
/// 3. Read the header through that locked descriptor. Only a version-40 or
///    -41 store with a `.wal` or `.wal.checkpoint` the engine cannot replay
///    (`unreplayable_wal`), or an empty file
///    with at least one sidecar
///    ([`LADYBUG_SIDECAR_SUFFIXES`](crate::LADYBUG_SIDECAR_SUFFIXES)) next to
///    it, goes on; anything else is left alone (`Ok(false)`).
/// 4. Refuse a symbolic link: removing it would leave the target and its
///    `.wal`, and the next open would create a fresh file in place of the
///    link. Delete the target by hand.
/// 5. Still holding the lock: remove every sidecar (the WAL ones last), then
///    truncate the store to 0 bytes through the locked descriptor, then
///    remove the store.
///
/// The truncation is for a late locker: a process (an old lbug 0.14 app, or
/// a newer engine) that opened the file before the unlink and locks it after
/// our descriptor closes then finds an empty store, not the version-40 one.
/// The remaining window, a process that opened the file before the
/// truncation and reads through its own descriptor after it, is accepted.
///
/// The removal is not atomic, but a failure partway (a sidecar that cannot be
/// removed: permissions, `EBUSY`, a directory in its place) can be retried:
/// the sidecars go first, the WAL ones last, so until they are all gone the
/// store still matches; once they are, a failed truncation or unlink leaves
/// either a version-40 store without a WAL (which the adapter opens, the
/// WAL's commits discarded as asked) or an empty file with no sidecars,
/// which the engine initialises as a fresh store. Fix the cause and call it again. An empty store with sidecars
/// (what earlier, unreleased builds of this function left when a sidecar
/// removal failed after the truncation) is removed too: the engine cannot
/// open it, as it refuses a WAL whose database id is not the (new) store's. Once lbug has
/// tried, the file is no longer empty (it holds a fresh header) and is left
/// alone here; lbug's own error then names the `.wal` to delete. Residual,
/// of the same class as the late locker below: a process that has created
/// the file (`open(O_CREAT)`) but not yet taken lbug's lock (`F_SETLK`)
/// while a stale sidecar such as `.shadow` or `.tmp` sits next to it sees
/// this function remove the file it is creating, and loses that new store.
///
/// The claim in step 1 is keyed by the store's canonical path, so it does
/// not see a hard link to the same file, a second copy of this crate's
/// statics in one process, or lbug used directly by other code in this
/// process; a store open in any of those ways is not protected by step 1
/// (step 2 cannot see it either: POSIX record locks never conflict within one
/// process).
///
/// Cases that leave the store in place: another process holds it (an error,
/// "in use by another process"); the file cannot be opened read-write, for
/// example a read-only (0444) store (`Ok(false)`: delete it by hand).
///
/// POSIX only: on other platforms it does nothing and returns `Ok(false)`, so
/// delete such a store by hand there.
///
/// # Errors
/// [`GraphDBError::InitializationError`] for an unexpandable `~` path, and
/// [`GraphDBError::DatabaseError`] when another process holds the store, the
/// path is a symbolic link to a refused store (or to an empty one with
/// sidecars), or a file cannot be removed.
pub fn remove_legacy_store(db_path: &str) -> GraphDBResult<bool> {
    let resolved = resolve_store_path(db_path)?;
    if is_in_memory(&resolved) {
        return Ok(false);
    }
    let path = std::path::Path::new(&resolved);
    // 1. Before anything touches the file: a store this process has open must
    //    not see a descriptor opened and closed on it.
    let Ok(_claim) = StoreClaim::acquire(path, "ladybug graph") else {
        return Ok(false);
    };
    remove_unclaimed_legacy_store(&resolved)
}

/// Steps 2-5 of [`remove_legacy_store`], for a path this process has claimed.
#[cfg(unix)]
fn remove_unclaimed_legacy_store(resolved: &str) -> GraphDBResult<bool> {
    let path = std::path::Path::new(resolved);
    // 2. Open (following a link, so a link to a healthy store is left alone
    //    below) and lock as lbug does.
    let Ok(mut file) = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
    else {
        // Absent, a directory, or unreadable: nothing this can decide on.
        return Ok(false);
    };
    if !try_lock_whole_file(&file).map_err(|e| {
        GraphDBError::DatabaseError(format!("could not lock the graph store {resolved}: {e}"))
    })? {
        return Err(GraphDBError::DatabaseError(format!(
            "the graph store at {resolved} is in use by another process; close it there \
             before removing the store"
        )));
    }
    // 3. The header, through the locked descriptor: a version-40 store with
    //    a WAL the engine cannot replay, or the empty leftover of one whose
    //    sidecars are still there.
    let header = read_header_prefix(&mut file).map_err(|e| {
        GraphDBError::DatabaseError(format!("could not read the graph store {resolved}: {e}"))
    })?;
    let leftover = if is_pre_0_18_version(header_storage_version(&header))
        && unreplayable_wal(resolved).is_some()
    {
        false
    } else if header.is_empty() && has_sidecar(resolved) {
        true
    } else {
        return Ok(false);
    };
    // 4. A link would be removed and its target kept.
    let is_link = std::fs::symlink_metadata(path)
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false);
    if is_link {
        let what = if leftover {
            "the empty graph store left by an interrupted removal"
        } else {
            "the version-40/41 graph store with a pending WAL"
        };
        return Err(GraphDBError::DatabaseError(format!(
            "{what} at {resolved} is a symbolic link; not removing it (its target and .wal \
             would stay). Delete the link target and its sidecars by hand"
        )));
    }
    // 5. Under the lock: sidecars first, the WAL ones last, so a failure
    //    here leaves the store matching and a rerun finds it again; then
    //    empty the store for a late locker, then remove it.
    let remove = |p: &str| match std::fs::remove_file(p) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(GraphDBError::DatabaseError(format!(
            "could not remove the legacy graph store file {p}: {e}; fix that and run the \
             removal again"
        ))),
    };
    let (wals, others): (Vec<&str>, Vec<&str>) = crate::LADYBUG_SIDECAR_SUFFIXES
        .iter()
        .partition(|suffix| WAL_SIDECAR_SUFFIXES.contains(suffix));
    for suffix in others.into_iter().chain(wals) {
        remove(&format!("{resolved}{suffix}"))?;
    }
    file.set_len(0).map_err(|e| {
        GraphDBError::DatabaseError(format!(
            "could not truncate the graph store {resolved}: {e}"
        ))
    })?;
    remove(resolved)?;
    tracing::warn!(
        path = %resolved,
        leftover,
        "removed a pre-0.18 (storage version 40/41) Ladybug store with a pending WAL, which \
         this build refuses to open"
    );
    // `file` closes here, releasing the lock; the store is not open anywhere
    // else in this process (step 1), so no lock of ours is lost.
    drop(file);
    Ok(true)
}

/// Whether any of the [`LADYBUG_SIDECAR_SUFFIXES`](crate::LADYBUG_SIDECAR_SUFFIXES)
/// exists next to the store at `resolved` (as anything, a link included).
#[cfg(unix)]
fn has_sidecar(resolved: &str) -> bool {
    crate::LADYBUG_SIDECAR_SUFFIXES
        .iter()
        .any(|suffix| std::fs::symlink_metadata(format!("{resolved}{suffix}")).is_ok())
}

/// Not POSIX: lbug locks a single byte with `LockFileEx` there; this does not
/// replicate that, so it removes nothing.
#[cfg(not(unix))]
fn remove_unclaimed_legacy_store(resolved: &str) -> GraphDBResult<bool> {
    tracing::warn!(
        path = %resolved,
        "not removing a possible version-40/41 graph store with a pending WAL: only supported \
         on POSIX; delete it by hand"
    );
    Ok(false)
}

/// Take a non-blocking whole-file `fcntl` write lock on `file`, as lbug
/// does. `Ok(false)` when another process holds a conflicting lock.
#[cfg(unix)]
fn try_lock_whole_file(file: &std::fs::File) -> std::io::Result<bool> {
    use std::os::fd::AsRawFd;
    // SAFETY: an all-zero `flock` is a valid value of this plain C struct.
    let mut lock: libc::flock = unsafe { std::mem::zeroed() };
    lock.l_type = libc::F_WRLCK as _;
    lock.l_whence = libc::SEEK_SET as _;
    lock.l_start = 0;
    lock.l_len = 0;
    // SAFETY: the descriptor is open for the duration of the call (borrowed
    // from `file`) and `lock` is a valid, initialised `flock`.
    let rc = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETLK, &lock) };
    if rc == 0 {
        return Ok(true);
    }
    let err = std::io::Error::last_os_error();
    match err.raw_os_error() {
        Some(code) if code == libc::EAGAIN || code == libc::EACCES => Ok(false),
        _ => Err(err),
    }
}

cognee_config_core::config_section! {
    /// The embedded Ladybug (Kuzu) graph database. Registered by the Ladybug
    /// graph factory, so these settings exist only in builds with the
    /// `ladybug` feature.
    pub struct LadybugConfig in "graph.ladybug" {
        /// Maximum database size in bytes. Kuzu reserves this much address
        /// space up front, so keep it within the process's address-space limit.
        pub max_db_size: u64 = DEFAULT_MAX_DB_SIZE => {
            env: ["GRAPH_MAX_DB_SIZE"],
            alias: ["graph_max_db_size"],
            secret: false,
        },
        /// Deprecated, no effect (SDK-1694 F5). It used to open a store
        /// lbug 0.12-0.14 wrote, which earlier builds refused before opening;
        /// the linked engine opens and upgrades such stores itself, so there
        /// is nothing left to override. Still accepted, so a configuration
        /// that sets it keeps loading; setting it to `true` logs a warning.
        /// To be removed in a later release.
        pub allow_unsafe_legacy_store: bool = false => {
            env: ["GRAPH_LADYBUG_ALLOW_UNSAFE_LEGACY_STORE"],
            alias: [],
            secret: false,
        },
    }
}

/// How [`LadybugAdapter::with_options`] opens a store.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LadybugOpenOptions {
    /// Maximum database size in bytes ([`LadybugConfig::max_db_size`]).
    pub max_db_size: u64,
    /// Deprecated, no effect: see [`LadybugConfig::allow_unsafe_legacy_store`].
    /// `true` only logs a warning at open.
    #[deprecated(
        note = "no effect: the linked Ladybug engine opens and upgrades lbug 0.12-0.14 \
                stores itself (SDK-1694 F5)"
    )]
    pub allow_unsafe_legacy_store: bool,
}

#[allow(
    deprecated,
    reason = "sets the deprecated field to its default so callers can keep using ..Default"
)]
impl Default for LadybugOpenOptions {
    fn default() -> Self {
        Self {
            max_db_size: DEFAULT_MAX_DB_SIZE,
            allow_unsafe_legacy_store: false,
        }
    }
}

#[allow(
    deprecated,
    reason = "carries the deprecated key through, so the open can warn that it is ignored"
)]
impl From<&LadybugConfig> for LadybugOpenOptions {
    fn from(config: &LadybugConfig) -> Self {
        Self {
            max_db_size: config.max_db_size,
            allow_unsafe_legacy_store: config.allow_unsafe_legacy_store,
        }
    }
}

use crate::types::parse_audit_timestamp;
use crate::{EdgeData, GraphDBError, GraphDBResult, GraphDBTrait, GraphNode, NodeData};

/// Keywords a read-only raw query may not contain (outside string literals,
/// comments, backquoted names and `x.property` access). lbug 0.23 classes
/// several of these statements as read-only transactions although they act
/// outside the graph: `COPY … TO` and `EXPORT DATABASE` write files, `LOAD
/// FROM` (also mid-query), `COPY FROM` and `IMPORT DATABASE` read them,
/// `INSTALL` / `LOAD EXTENSION` bring in native code, and `ATTACH` / `DETACH`
/// / `USE` switch databases. Matching the word anywhere rather than only in
/// the leading position also covers a mid-query `LOAD FROM` and comment
/// syntaxes this scan does not skip; a variable or alias spelled like one of
/// these is refused too, which fails closed.
const READ_ONLY_DENIED_KEYWORDS: &[&str] = &[
    "ATTACH",
    "COPY",
    "DETACH",
    "EXPORT",
    "IMPORT",
    "INSTALL",
    "LOAD",
    "UNINSTALL",
    "USE",
];

/// Procedures a read-only raw query may not `CALL`: they build or drop an
/// index or a projected graph, or clear state, rather than read.
const READ_ONLY_DENIED_PROCEDURES: &[&str] = &[
    "CLEAR_WARNINGS",
    "CREATE_FTS_INDEX",
    "CREATE_VECTOR_INDEX",
    "DROP_FTS_INDEX",
    "DROP_PROJECTED_GRAPH",
    "DROP_VECTOR_INDEX",
    "PROJECT_GRAPH",
    "PROJECT_GRAPH_CYPHER",
];

/// A token of a Cypher query, as far as [`refuse_side_effecting_statement`]
/// needs one.
#[derive(Debug, PartialEq)]
enum CypherToken {
    /// A bare word, upper-cased; `after_dot` when it follows `.` (a property).
    Word {
        text: String,
        after_dot: bool,
    },
    /// A string literal or a backquoted name; its content is never a keyword.
    Quoted,
    /// A number literal; it ends where lbug's number tokens end, so a word
    /// glued after it is a separate token.
    Number,
    /// A `$` parameter: `$name` or `$123`.
    Parameter,
    Symbol(char),
}

/// Split `query` into [`CypherToken`]s, skipping whitespace, `//` and `/* */`
/// comments.
///
/// Token boundaries follow lbug's lexer (`lbug-src/src/antlr4/Cypher.g4`),
/// which needs no space between tokens (`( oC_ReadingClause SP? )*`): a
/// keyword glued to a number (`1LOAD`), a parameter (`$1LOAD`), a literal or a
/// comment is still a keyword there, so it must be one here. Where this
/// splitter cannot match lbug exactly it splits *more* (a word only starts
/// with an XID_Start letter or `_` and continues with XID_Continue
/// characters, which lbug's `ID_Start`/`ID_Continue` contain), so a doubt
/// refuses a query rather than hiding a keyword.
fn cypher_tokens(query: &str) -> Vec<CypherToken> {
    let chars: Vec<char> = query.chars().collect();
    let len = chars.len();
    let is_digit = |at: usize| chars.get(at).is_some_and(char::is_ascii_digit);
    let is_word_start = |c: char| c == '_' || unicode_ident::is_xid_start(c);
    let is_word_part = |c: char| unicode_ident::is_xid_continue(c);
    let mut tokens = Vec::new();
    let mut i = 0;
    while i < len {
        let c = chars[i];
        let next = chars.get(i + 1).copied();
        if c.is_whitespace() {
            i += 1;
        } else if c == '/' && next == Some('/') {
            // `'//' ~[\n\r]* CR? ( LF | EOF )`: a lone `\r` does not end
            // the comment, it makes it no comment at all.
            let mut end = i + 2;
            while end < len && !matches!(chars[end], '\n' | '\r') {
                end += 1;
            }
            if end < len && chars[end] == '\r' {
                end += 1;
                if end < len && chars[end] != '\n' {
                    tokens.push(CypherToken::Symbol(c));
                    i += 1;
                    continue;
                }
            }
            i = end;
        } else if c == '/' && next == Some('*') {
            // `'/*' ( ~[*] | '*' ~[/] )* '*/'`: a `*` not followed by `/`
            // takes the next character with it (so `**/` does not close),
            // and a comment lbug cannot close is no comment.
            let mut end = i + 2;
            let mut closed = false;
            while end < len {
                if chars[end] != '*' {
                    end += 1;
                } else if chars.get(end + 1) == Some(&'/') {
                    end += 2;
                    closed = true;
                    break;
                } else {
                    end += 2;
                }
            }
            if closed {
                i = end;
            } else {
                tokens.push(CypherToken::Symbol(c));
                i += 1;
            }
        } else if matches!(c, '\'' | '"' | '`') {
            i += 1;
            while i < len && chars[i] != c {
                // Strings take backslash escapes; backquoted names do not.
                if chars[i] == '\\' && c != '`' {
                    i += 1;
                }
                i += 1;
            }
            i += 1;
            tokens.push(CypherToken::Quoted);
        } else if c.is_ascii_digit() || (c == '.' && is_digit(i + 1)) {
            // `DecimalInteger`, `RegularDecimalReal` (`1.5`, `.5`) or
            // `ExponentDecimalReal` (`1e5`, `1.5e-3`): digits only, so a
            // letter after them starts the next token. lbug has no hex or
            // octal literals.
            while is_digit(i) {
                i += 1;
            }
            if chars.get(i) == Some(&'.') && is_digit(i + 1) {
                i += 1;
                while is_digit(i) {
                    i += 1;
                }
            }
            if matches!(chars.get(i), Some('e' | 'E')) {
                let digits_at = if chars.get(i + 1) == Some(&'-') {
                    i + 2
                } else {
                    i + 1
                };
                if is_digit(digits_at) {
                    i = digits_at;
                    while is_digit(i) {
                        i += 1;
                    }
                }
            }
            tokens.push(CypherToken::Number);
        } else if c == '$' && next.is_some_and(|n| n.is_ascii_digit() || is_word_start(n)) {
            // `'$' ( oC_SymbolicName | DecimalInteger )`. A backquoted name
            // after `$` is left to the next round, as a quoted token.
            i += 1;
            if chars[i].is_ascii_digit() {
                while is_digit(i) {
                    i += 1;
                }
            } else {
                while i < len && is_word_part(chars[i]) {
                    i += 1;
                }
            }
            tokens.push(CypherToken::Parameter);
        } else if is_word_start(c) {
            let start = i;
            while i < len && is_word_part(chars[i]) {
                i += 1;
            }
            let after_dot = matches!(tokens.last(), Some(CypherToken::Symbol('.')));
            tokens.push(CypherToken::Word {
                // lbug's keywords are ASCII case-insensitive (`( 'L' | 'l' )`).
                text: chars[start..i]
                    .iter()
                    .collect::<String>()
                    .to_ascii_uppercase(),
                after_dot,
            });
        } else {
            tokens.push(CypherToken::Symbol(c));
            i += 1;
        }
    }
    tokens
}

/// Refuse a read-only raw query that would act outside the graph (see
/// [`READ_ONLY_DENIED_KEYWORDS`]), `CALL` a writing procedure (see
/// [`READ_ONLY_DENIED_PROCEDURES`]) or set an option (`CALL name = value`).
/// Rust-only hardening: Python runs the query as given (see
/// [`GraphDBTrait::query_read_only`]).
fn refuse_side_effecting_statement(query: &str) -> GraphDBResult<()> {
    let tokens = cypher_tokens(query);
    for (index, token) in tokens.iter().enumerate() {
        let CypherToken::Word {
            text,
            after_dot: false,
        } = token
        else {
            continue;
        };
        if READ_ONLY_DENIED_KEYWORDS.contains(&text.as_str()) {
            return Err(GraphDBError::QueryError(format!(
                "refused a {text} statement: only read-only queries that stay inside \
                 the graph run here"
            )));
        }
        if text == "CALL" {
            let refused = match tokens.get(index + 1) {
                Some(CypherToken::Word { text: name, .. }) => {
                    tokens.get(index + 2) == Some(&CypherToken::Symbol('='))
                        || READ_ONLY_DENIED_PROCEDURES.contains(&name.as_str())
                }
                // A backquoted procedure name cannot be checked against the
                // list, so it is refused.
                Some(CypherToken::Quoted) => true,
                _ => false,
            };
            if refused {
                return Err(GraphDBError::QueryError(
                    "refused a CALL that sets an option or runs a writing procedure: \
                     only read-only queries run here"
                        .to_string(),
                ));
            }
        }
    }
    Ok(())
}

/// Strip control characters (`\u{0000}`–`\u{001F}`, except `\t`, `\n`, `\r`)
/// from all string values inside a `serde_json::Value` tree.
///
/// LLM-extracted text occasionally contains stray control characters.
/// They carry no semantic value and corrupt the JSON round-trip through
/// Ladybug's text property storage, so we remove them at the write boundary.
fn sanitize_json_value(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::String(s)
            if s.bytes()
                .any(|b| b < 0x20 && b != b'\t' && b != b'\n' && b != b'\r') =>
        {
            *s = s
                .chars()
                .filter(|&c| c >= '\u{0020}' || c == '\t' || c == '\n' || c == '\r')
                .collect();
        }
        serde_json::Value::Array(arr) => {
            for item in arr {
                sanitize_json_value(item);
            }
        }
        serde_json::Value::Object(map) => {
            for val in map.values_mut() {
                sanitize_json_value(val);
            }
        }
        _ => {}
    }
}

/// Defence-in-depth: escape unescaped control characters in a raw JSON
/// string read back from Ladybug, so that `serde_json::from_str` succeeds.
///
/// The primary sanitisation happens on _write_ (see [`sanitize_json_value`]),
/// but data that was stored before the write-side fix still needs this.
fn sanitize_json_control_chars(s: &str) -> Cow<'_, str> {
    if s.bytes().any(|b| b < 0x20) {
        let mut out = String::with_capacity(s.len());
        for ch in s.chars() {
            if ch < '\u{0020}' && ch != '\n' && ch != '\r' && ch != '\t' {
                out.push_str(&format!("\\u{:04x}", ch as u32));
            } else if ch == '\n' {
                out.push_str("\\n");
            } else if ch == '\r' {
                out.push_str("\\r");
            } else if ch == '\t' {
                out.push_str("\\t");
            } else {
                out.push(ch);
            }
        }
        Cow::Owned(out)
    } else {
        Cow::Borrowed(s)
    }
}

/// Ladybug graph database adapter.
///
/// This adapter provides a complete implementation of GraphDBTrait using
/// the Ladybug (lbug) embedded graph database.
///
/// Parity note:
/// Python documents the default file-backed deployment model as a single
/// owning process for SQLite/Ladybug/LanceDB access (for example via the
/// API server `--api-url` mode and single-worker session locks), while also
/// supporting an opt-in Redis-backed shared Ladybug lock for multi-process
/// coordination. Rust currently matches the default single-process model:
/// overlapping writes are serialized in-process, and cross-process locking is
/// intentionally out of scope.
///
/// Within one process there is exactly one live adapter per database file: a
/// second open of a path this process already holds fails with
/// [`GraphDBError::StoreInUse`] (see `OpenDatabase`). Python reaches the same
/// end differently — its process-wide engine cache hands every caller with the
/// same config one shared adapter — whereas each Rust engine handle builds its
/// own, so a second one is refused rather than shared.
///
/// # Schema
///
/// The adapter creates the following schema:
///
/// ```cypher
/// CREATE NODE TABLE Node (
///     id STRING PRIMARY KEY,
///     name STRING,
///     type STRING,
///     created_at TIMESTAMP,
///     updated_at TIMESTAMP,
///     properties STRING  -- JSON-encoded additional properties
/// )
///
/// CREATE REL TABLE EDGE (
///     FROM Node TO Node,
///     relationship_name STRING,
///     created_at TIMESTAMP,
///     updated_at TIMESTAMP,
///     properties STRING  -- JSON-encoded edge properties
/// )
/// ```
///
/// # Example
///
/// ```ignore
/// use cognee_graph::{LadybugAdapter, GraphDBTrait};
/// use cognee_models::Entity;
///
/// let adapter = LadybugAdapter::new("./my_graph").await?;
/// adapter.initialize().await?;
///
/// // Add nodes
/// let entity = Entity::new("Alice", entity_type, Some("dataset-1"));
/// adapter.add_node(&entity).await?;
/// ```
pub struct LadybugAdapter {
    db_path: String,
    /// The embedded database handle, `None` once [`LadybugAdapter::close`] has
    /// taken it.
    ///
    /// The slot sits around the inner `Arc<Database>` rather than around the
    /// outer `Arc<dyn GraphDBTrait>` on purpose: `close` must work while a
    /// pipeline still holds a trait-object clone, which is only possible if the
    /// closed state lives *inside* the shared handle. This is the same reason
    /// sqlx puts its closed flag inside `PoolInner` instead of relying on the
    /// `Pool` wrapper being dropped.
    ///
    /// `std::sync::RwLock`, not `tokio::sync::RwLock`: the guard is never held
    /// across an `.await` (every accessor clones the `Arc` out and releases it
    /// immediately), and a tokio lock would force the accessor to be `async` and
    /// churn all ten query sites for no gain.
    db: std::sync::RwLock<Option<Arc<OpenDatabase>>>,
    /// Serializes overlapping writes within one process. Single-process
    /// assumption: cross-process locking is intentionally out of scope.
    ///
    /// `tokio::sync::Mutex`, not `std::sync::Mutex`, and the reason is
    /// [`Self::flush`] rather than anything the write paths do themselves.
    /// Nothing awaits while holding this guard, so a blocking mutex would be
    /// correct — but a flush holds it for the whole of a CHECKPOINT (~1.5 s for
    /// a 660 KB WAL, and real stores are larger), and with a blocking mutex
    /// every writer that arrives in that window parks a *runtime worker* on
    /// `lock()` for the duration. A cognify writing while the app is
    /// backgrounded is exactly that case. An async lock lets the waiting writer
    /// yield instead, so the checkpoint costs the graph its serialization point
    /// and nothing else.
    ///
    /// It is behind an `Arc` so `flush` can take an `OwnedMutexGuard` and hand
    /// it to the `spawn_blocking` task that runs the CHECKPOINT — acquired on
    /// the async side, released when that task ends.
    ///
    /// The lbug query under the guard still runs inline on the calling task;
    /// that is true of every query in this adapter (reads included) and is not
    /// what this lock type is about.
    write_lock: Arc<Mutex<()>>,
    /// Held *shared* for the whole of every read query, and taken *exclusively*
    /// — and only ever with `try_write` — by [`Self::flush`].
    ///
    /// This is not a correctness lock for lbug; it is the in-process knowledge
    /// lbug does not have. `TransactionManager::checkpoint()` takes lbug's own
    /// `mtxForSerializingPublicFunctionCalls` and holds it while it waits for
    /// every active transaction to leave — but a read-only transaction leaves
    /// via `commit()`, which needs that same mutex. A read that is already in
    /// flight when a CHECKPOINT starts therefore *cannot* leave: the checkpoint
    /// spins for the full `DEFAULT_CHECKPOINT_WAIT_TIMEOUT_IN_MICROS` (5 s),
    /// every new query blocks behind the mutex for that whole time, and the
    /// checkpoint then throws anyway. Five seconds of frozen graph, for nothing.
    ///
    /// So the decision is made on this side, before lbug is asked: if a read is
    /// in flight, do not start a checkpoint at all. `flush` never *blocks* on
    /// this gate (`try_write` only), which is what makes the ordering
    /// `write_lock` → `read_gate` deadlock-free even though a writer holding
    /// `write_lock` may go on to take the gate shared inside `execute_query`.
    read_gate: Arc<RwLock<()>>,
}

/// The lbug `Database` together with this process's claim on its file.
///
/// lbug's own lock is a POSIX `fcntl` record lock, which is owned by the
/// process, so it never stops a second `Database` on a path this process
/// already has open — and two instances on one file destroy each other's
/// writes (`tests/ladybug_stale_instance.rs`). The [`StoreClaim`] is the
/// in-process guard: [`LadybugAdapter::with_max_db_size`] takes it before
/// opening, and a second open of the same path fails with
/// [`GraphDBError::StoreInUse`] while it is held.
///
/// It lives *next to the `Database`*, not in the adapter, because the database
/// can outlive the adapter's slot: [`LadybugAdapter::close`] empties the slot,
/// but a query still in flight holds its own `Arc` and keeps the file open
/// until it finishes. The claim is released exactly when the last such `Arc`
/// drops. Field order is load-bearing: `db` drops (and runs lbug's destructor
/// checkpoint) before `claim` lets a new open in.
struct OpenDatabase {
    db: Database,
    /// `None` for an in-memory database, which has no file to share.
    claim: Option<StoreClaim>,
}

impl std::ops::Deref for OpenDatabase {
    type Target = Database;

    fn deref(&self) -> &Database {
        &self.db
    }
}

/// How many times [`LadybugAdapter::flush`] re-checks for a quiet moment before
/// giving up, and how long it waits between the attempts.
///
/// Reads are short; a flush arriving next to one usually only has to let it
/// finish. The product is the worst case a flush can cost when readers never go
/// quiet (~200 ms, spent in `tokio::time::sleep` and so on no thread at all),
/// which is two orders of magnitude below the 5 s stall this avoids.
const FLUSH_QUIESCE_ATTEMPTS: u32 = 5;
const FLUSH_QUIESCE_BACKOFF: std::time::Duration = std::time::Duration::from_millis(50);

impl LadybugAdapter {
    /// Number of columns in node query: id, name, type, properties
    pub const NODE_QUERY_COLUMN_COUNT: usize = 4;

    /// Number of columns in edge query: source_id, target_id, relationship_name, properties
    pub const EDGE_QUERY_COLUMN_COUNT: usize = 4;

    /// Create a new Ladybug adapter.
    ///
    /// # Arguments
    /// * `db_path` - Path to the database directory
    ///
    /// # Returns
    /// A new LadybugAdapter instance
    ///
    /// # Errors
    /// Returns GraphDBError::InitializationError if database creation fails
    ///
    pub async fn new(db_path: &str) -> GraphDBResult<Self> {
        Self::with_options(db_path, LadybugOpenOptions::default()).await
    }

    /// [`LadybugAdapter::new`] with an explicit maximum database size in bytes
    /// (see [`LadybugConfig::max_db_size`]).
    ///
    /// # Errors
    /// As [`LadybugAdapter::with_options`].
    pub async fn with_max_db_size(db_path: &str, max_db_size: u64) -> GraphDBResult<Self> {
        Self::with_options(
            db_path,
            LadybugOpenOptions {
                max_db_size,
                ..LadybugOpenOptions::default()
            },
        )
        .await
    }

    /// Open the store at `db_path` with explicit [`LadybugOpenOptions`].
    ///
    /// Every store from storage version 40 (lbug 0.12-0.16) up to
    /// [`LBUG_STORAGE_VERSION`] opens, and the engine rewrites an older one's
    /// header to the current version at its first checkpoint, after which
    /// older engines cannot open it. Stores lbug 0.12-0.14 wrote
    /// ([`is_lbug_014_store`]), which earlier builds refused before opening,
    /// are among them (SDK-1694 F5). The cases the engine still cannot read
    /// get an actionable error (see `open_error`).
    ///
    /// One exception is refused before the engine sees it: a store at
    /// storage version 40 or 41 (lbug 0.12-0.17) next to a WAL that lbug
    /// wrote, whose commits the engine would drop silently (see
    /// `refuse_pre_0_18_wal`). If another process holds that store open, the
    /// error says so instead: its WAL is live, not left behind. The store and its
    /// sidecars are left untouched; [`remove_legacy_store`] (and
    /// `prune_system` with the graph) removes it. A WAL in the lbug 0.18+
    /// format, this engine's own included, is replayed. A version-40 or -41
    /// store that opens is checkpointed at once, which upgrades its header before
    /// anything is written (see `upgrade_version_40_header`).
    ///
    /// # Errors
    /// [`GraphDBError::StoreInUse`] if this process already has `db_path` open
    /// (an earlier adapter that is not closed yet, or a closed one whose last
    /// in-flight query has not finished); see [`OpenDatabase`].
    /// [`GraphDBError::InitializationError`] if the store is a refused
    /// version-40/41 store with an lbug 0.12-0.17 WAL, another process holds
    /// such a store, or database creation fails.
    pub async fn with_options(db_path: &str, options: LadybugOpenOptions) -> GraphDBResult<Self> {
        let max_db_size = options.max_db_size;
        #[allow(deprecated, reason = "read only to warn that it is ignored")]
        if options.allow_unsafe_legacy_store {
            // Once per process: per-dataset storage opens one store per
            // dataset, and each would repeat it.
            static DEPRECATED_OVERRIDE_WARNED: std::sync::Once = std::sync::Once::new();
            DEPRECATED_OVERRIDE_WARNED.call_once(|| {
                tracing::warn!(
                "graph.ladybug.allow_unsafe_legacy_store (GRAPH_LADYBUG_ALLOW_UNSAFE_LEGACY_STORE) \
                 is deprecated and has no effect: the Ladybug engine opens and upgrades lbug \
                 0.12-0.14 stores itself; remove the setting"
                );
            });
        }
        // One resolved path for the claim and the engine: lbug expands a
        // leading `~` itself, so the literal path would claim a file the
        // engine never opens (and `open_error` would read another header).
        let resolved = resolve_store_path(db_path)?;
        let db_path = resolved.as_str();
        // lbug opens an in-memory database for an empty path or `:memory:`;
        // each is private to its instance, so there is nothing to claim.
        let claim = if is_in_memory(db_path) {
            None
        } else {
            Some(StoreClaim::acquire(
                std::path::Path::new(db_path),
                "ladybug graph",
            )?)
        };
        // After the claim (so a second live open is still `StoreInUse`) and
        // before the engine touches the file.
        let pre_0_18 = claim
            .as_ref()
            .and_then(|_| read_store_storage_version(std::path::Path::new(db_path)))
            .filter(|version| is_pre_0_18_version(Some(*version)));
        if let Some(version) = pre_0_18
            && let Some((wal, len)) = unreplayable_wal(db_path)
        {
            // A live writer in another process: not a WAL left behind.
            if held_by_another_process(db_path) {
                return Err(store_in_use_elsewhere(db_path));
            }
            return Err(refuse_pre_0_18_wal(db_path, version, &wal, len));
        }
        let config = SystemConfig::default().max_db_size(max_db_size);
        let db = Database::new(db_path, config).map_err(|e| open_error(db_path, e))?;
        if let Some(version) = pre_0_18 {
            upgrade_version_40_header(&db, db_path, version)?;
        }

        Ok(Self {
            db_path: db_path.to_string(),
            db: std::sync::RwLock::new(Some(Arc::new(OpenDatabase { db, claim }))),
            write_lock: Arc::new(Mutex::new(())),
            read_gate: Arc::new(RwLock::new(())),
        })
    }

    /// Get the database path.
    pub fn db_path(&self) -> &str {
        &self.db_path
    }

    /// Clone out the live database handle, or fail if the adapter is closed.
    ///
    /// Returning an owned `Arc` (rather than a guard) is what keeps the lock off
    /// the query path: the handle stays alive for the whole query via the clone,
    /// while the `RwLock` is released before `Connection::new` is even called.
    fn db(&self) -> GraphDBResult<Arc<OpenDatabase>> {
        // Poison means a previous holder panicked mid-query; there is nothing to
        // recover, so surface it the same way the adjacent `write_lock` does
        // rather than panicking a second time.
        let guard = self.db.read().map_err(|_| {
            GraphDBError::ConnectionError("Ladybug database lock poisoned".to_string())
        })?;
        guard
            .as_ref()
            .map(Arc::clone)
            .ok_or_else(|| GraphDBError::ConnectionError("graph database is closed".to_string()))
    }

    /// Stop serving queries and checkpoint the `.wal` into the main database
    /// file.
    ///
    /// **A `Drop` is not a close, and a `Drop` at an unspecified time is worse.**
    /// lbug runs its checkpoint in `Database`'s destructor and swallows every
    /// failure (`lbug-src/src/main/database.cpp` wraps it in `catch (...) {}`),
    /// so relying on the destructor means (a) the `.wal` — measured at 660 KB
    /// after a 500-node/490-edge write — sits on disk until the last `Arc`
    /// happens to go away, and (b) the checkpoint lands on whatever thread drops
    /// the last clone, which inside an `async fn` is a runtime worker blocked for
    /// up to ~1.5 s. Closing explicitly makes both deterministic.
    ///
    /// The checkpoint **and** the drop run together on
    /// [`tokio::task::spawn_blocking`], and the join is awaited: both are
    /// synchronous and file-bound, so running either inline would block the
    /// calling worker — and on a current-thread runtime it would also stall the
    /// timer, which is how a caller's `tokio::time::timeout` around this close
    /// stops being able to fire at all (the CLI's teardown does exactly that).
    /// Awaiting the join is what makes a subsequent `warm()` on the same path
    /// safe: it must not race this checkpoint, or it hits lbug's file lock.
    ///
    /// # What is and is not released when this returns
    ///
    /// Guaranteed: the slot is empty, so no *new* query can start — every clone
    /// of this adapter fails with `graph database is closed` rather than silently
    /// reopening the file — and a checkpoint has been attempted.
    ///
    /// **Not** guaranteed: that the file descriptor and lbug's write lock are
    /// gone. [`Self::db`] hands out owned `Arc<Database>` clones that a query
    /// holds for its duration, so if one is in flight this drops a reference
    /// rather than the last one, and the descriptor closes when that query
    /// finishes. `Ok(())` therefore means "closed to new work and checkpointed",
    /// not "the file is free"; a caller that needs the file free (to reopen it,
    /// or to delete its directory) must first stop issuing queries. A reopen of
    /// the same path in that window is refused with [`GraphDBError::StoreInUse`]
    /// rather than opening a second instance next to the first; the path is
    /// claimable again the moment the last query lets go.
    ///
    /// Idempotent.
    pub async fn close(&self) -> GraphDBResult<()> {
        // Take the handle out under the lock, then release the lock before the
        // (potentially slow) checkpoint, so a concurrent accessor observes
        // "closed" immediately instead of blocking on it.
        let taken = {
            let mut guard = self.db.write().map_err(|_| {
                GraphDBError::ConnectionError("Ladybug database lock poisoned".to_string())
            })?;
            guard.take()
        };
        let Some(db) = taken else {
            // Already closed — idempotent no-op.
            return Ok(());
        };

        let path = self.db_path.clone();
        let checkpoint_path = path.clone();
        tokio::task::spawn_blocking(move || {
            // Best-effort explicit checkpoint before the drop. lbug's destructor
            // swallows checkpoint failures, so doing it here is the only way the
            // outcome is observable at all. It must never propagate: an explicit
            // CHECKPOINT legitimately fails on a read-only or in-memory database,
            // and it must never skip the drop below, which is what releases this
            // reference to the descriptor.
            if let Ok(conn) = Connection::new(&db)
                && let Err(e) = conn.query("CHECKPOINT")
            {
                tracing::debug!(error = %e, path = %checkpoint_path, "ladybug CHECKPOINT before close failed; the destructor will retry");
            }
            drop(db);
        })
        .await
        .map_err(|e| {
            GraphDBError::ConnectionError(format!(
                "failed to join the ladybug close for {path}: {e}"
            ))
        })
    }

    /// Checkpoint the `.wal` into the main database file **without closing**.
    ///
    /// The graph twin of `QdrantAdapter::flush_shard`, and it exists for exactly
    /// the same failure: a store that is visibly full in-session and reloads
    /// knowing about nothing.
    ///
    /// lbug only folds the `.wal` into the main file at a checkpoint, and a
    /// checkpoint only happens in three places: an explicit `CHECKPOINT`, the
    /// `Database` destructor, and the auto-checkpoint that fires when the `.wal`
    /// passes `checkpoint_threshold` (16 MB). On a phone none of the three is
    /// reliable — the destructor never runs when Android kills a backgrounded
    /// process, and an auto-checkpoint mid-pipeline is the racy one (it waits for
    /// active transactions to leave, then releases that lock *before* writing, so
    /// a concurrent read can make it either time out or tear). Everything written
    /// since the last checkpoint then rests entirely on the `.wal` being replayed
    /// at the next open, which is one unlucky truncation away from being gone.
    ///
    /// Calling this at a quiet point — the end of a cognify, an app going to the
    /// background — makes the data durable *there*, where nothing is in flight,
    /// instead of at a moment lbug picks.
    ///
    /// **Never fails the caller.** An explicit `CHECKPOINT` legitimately fails on
    /// a read-only or in-memory database. That is not a reason to fail the
    /// cognify that just succeeded, so a failed checkpoint is downgraded to a
    /// warning: the state that leaves behind is the state every write was
    /// already in before this method existed. It is, however, *reported* —
    /// `Ok(false)` means "no checkpoint happened", and the caller is expected to
    /// pass that on rather than claim a durability it did not get.
    ///
    /// **It also refuses to start while a read is in flight**, and that refusal
    /// is the point rather than a limitation. lbug's `checkpoint()` holds
    /// `mtxForSerializingPublicFunctionCalls` while it waits for active
    /// transactions to leave, and a read-only transaction leaves via `commit()`,
    /// which needs that same mutex — so an in-flight read cannot leave, the
    /// checkpoint burns its full 5 s timeout with the whole store blocked behind
    /// the mutex, and then throws. [`Self::read_gate`] lets this side see that
    /// coming: a flush that finds readers active waits a few short beats for
    /// them to drain and otherwise returns `Ok(false)` without ever calling
    /// CHECKPOINT. A skipped flush leaves exactly the state the data was already
    /// in; a 5 s frozen graph does not.
    ///
    /// Unlike [`Self::close`] the handle stays in the slot, so the pool is intact
    /// and the next query serves normally. On a closed adapter this is a no-op
    /// that reports `Ok(true)`: `close` has already checkpointed.
    ///
    /// # Returns
    ///
    /// `Ok(true)` when the store is checkpointed (including the closed case,
    /// where it already was), `Ok(false)` when no checkpoint happened — a
    /// read-only store, a failed CHECKPOINT, readers that never went quiet, or
    /// a poisoned handle lock. `Err` only when the checkpoint task could not be
    /// joined at all.
    pub async fn flush(&self) -> GraphDBResult<bool> {
        // Deliberately not `self.db()`: its one error type conflates two very
        // different states. Closed means `close` already checkpointed, so
        // reporting `Ok(true)` is honest. Poisoned means a writer panicked
        // holding the handle lock — nothing has been checkpointed, and claiming
        // otherwise would silently disable every flush for the rest of the
        // process while each one reported success.
        let db = {
            let guard = match self.db.read() {
                Ok(guard) => guard,
                Err(_) => {
                    tracing::warn!(
                        path = %self.db_path,
                        "ladybug checkpoint skipped: the database handle lock is poisoned, so \
                         the store cannot be reached; nodes and edges written since the last \
                         successful checkpoint may not survive a process kill"
                    );
                    return Ok(false);
                }
            };
            match guard.as_ref() {
                Some(db) => Arc::clone(db),
                // A closed adapter has already checkpointed in `close`.
                None => return Ok(true),
            }
        };
        let path = self.db_path.clone();

        for attempt in 1..=FLUSH_QUIESCE_ATTEMPTS {
            // Order matters, and only in this direction. A writer holds
            // `write_lock` and *then* takes `read_gate` shared (some write paths
            // read first); taking `write_lock` first here means the two never
            // form a cycle. `read_gate` is additionally only ever tried, never
            // waited on, so this side cannot be the tail of one either.
            //
            // Awaited, not blocked on: the wait for a writer to finish belongs
            // to the task, not to a thread. An `OwnedMutexGuard` is what lets
            // the guard acquired here travel into the blocking task below, so
            // the lock is still held for the whole CHECKPOINT.
            let write_guard = Arc::clone(&self.write_lock).lock_owned().await;
            let read_gate = Arc::clone(&self.read_gate);
            let db = Arc::clone(&db);
            let path = path.clone();

            // Only the CHECKPOINT itself needs a thread: it is synchronous and
            // file-bound, and inline it would block a worker (and, on a
            // current-thread runtime, the timer with it).
            let outcome = tokio::task::spawn_blocking(move || {
                let _write_guard = write_guard;
                let _read_guard = match read_gate.try_write() {
                    Ok(guard) => guard,
                    Err(TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
                    // Readers are active. Give the guard back by returning: it
                    // drops with this closure, so a genuine writer is not parked
                    // behind a flush that is only waiting out the backoff.
                    Err(TryLockError::WouldBlock) => return None,
                };

                Some(
                    match Connection::new(&db).and_then(|conn| conn.query("CHECKPOINT")) {
                        Ok(_) => {
                            tracing::debug!(path = %path, attempt, "ladybug checkpoint complete");
                            true
                        }
                        Err(e) => {
                            tracing::warn!(
                                error = %e,
                                path = %path,
                                "ladybug checkpoint failed; nodes and edges written since the \
                                 last successful checkpoint may not survive a process kill"
                            );
                            false
                        }
                    },
                )
            })
            .await
            .map_err(|e| {
                GraphDBError::ConnectionError(format!("the ladybug checkpoint task panicked: {e}"))
            })?;

            if let Some(flushed) = outcome {
                return Ok(flushed);
            }
            tokio::time::sleep(FLUSH_QUIESCE_BACKOFF).await;
        }

        tracing::warn!(
            path = %path,
            attempts = FLUSH_QUIESCE_ATTEMPTS,
            "ladybug checkpoint skipped: graph reads stayed in flight, and starting a \
             CHECKPOINT under one stalls every query for five seconds and then fails \
             anyway; nodes and edges written since the last successful checkpoint may \
             not survive a process kill"
        );
        Ok(false)
    }

    /// Execute a query and convert results to JSON values.
    ///
    /// Helper method that executes a Cypher query and converts the QueryResult
    /// to a Vec of Vec of JSON values for easier processing.
    fn execute_query(&self, query: &str) -> GraphDBResult<Vec<Vec<serde_json::Value>>> {
        self.run_query(query, false)
    }

    /// [`execute_query`](Self::execute_query) for a query that must change
    /// nothing (see [`GraphDBTrait::query_read_only`]). Refused before it
    /// runs: a statement [`refuse_side_effecting_statement`] names, text
    /// lbug cannot prepare as one statement (so `RETURN 1; CREATE …` is
    /// refused whole), and a prepared statement lbug does not class as
    /// read-only.
    fn execute_read_only_query(&self, query: &str) -> GraphDBResult<Vec<Vec<serde_json::Value>>> {
        self.run_query(query, true)
    }

    #[instrument(
        name = "cognee.db.graph.query",
        level = "info",
        skip_all,
        fields(
            cognee.db.system = "ladybug",
            cognee.db.query = tracing::field::Empty,
            cognee.db.row_count = tracing::field::Empty,
        ),
        err,
    )]
    fn run_query(
        &self,
        query: &str,
        read_only: bool,
    ) -> GraphDBResult<Vec<Vec<serde_json::Value>>> {
        // Truncate-then-redact (locked decision 9). The 500-char
        // truncation must come BEFORE redact() so a redacted form
        // longer than 500 chars cannot be re-truncated and split the
        // literal `***REDACTED***` marker. Walk to the last UTF-8
        // char boundary at-or-before byte 500 so non-ASCII queries
        // do not panic on slicing.
        let truncated = if query.len() > 500 {
            let mut end = 500;
            while !query.is_char_boundary(end) {
                end -= 1;
            }
            &query[..end]
        } else {
            query
        };
        Span::current().record(COGNEE_DB_QUERY, redact(truncated).as_ref());

        let db = self.db()?;

        // Held for the whole read — connection, query and the row materialisation
        // that still has the transaction open — and for no other reason than to
        // tell a concurrent `flush` that this read exists. See `read_gate`:
        // lbug's CHECKPOINT cannot make an in-flight read leave, so the only
        // cheap fix is to not start one. Poison is unrecoverable and a read is
        // still worth attempting, so it is taken anyway.
        let _read_guard = match self.read_gate.read() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };

        let conn = Connection::new(&db).map_err(|e| {
            GraphDBError::ConnectionError(format!("Failed to create connection: {e}"))
        })?;

        let result = if read_only {
            // Checked before `prepare`, since binding `LOAD FROM` / `COPY FROM`
            // already opens the file it names.
            refuse_side_effecting_statement(query)?;
            // lbug refuses to prepare more than one statement, so a read
            // followed by a write cannot slip past the check below.
            let mut prepared = conn
                .prepare(query)
                .map_err(|e| GraphDBError::QueryError(format!("Query failed: {e}")))?;
            if !prepared.is_read_only() {
                return Err(GraphDBError::QueryError(
                    "refused a query that writes to the graph: only read-only \
                     queries run here"
                        .to_string(),
                ));
            }
            conn.execute(&mut prepared, Vec::new())
                .map_err(|e| GraphDBError::QueryError(format!("Query failed: {e}")))?
        } else {
            conn.query(query)
                .map_err(|e| GraphDBError::QueryError(format!("Query failed: {e}")))?
        };

        // lbug 0.23 converts each row fallibly; a value it cannot represent
        // fails the read rather than coming back as a silently wrong row.
        let rows: Vec<Vec<serde_json::Value>> = result
            .map(|row| row.map(|values| values.into_iter().map(Self::lbug_value_to_json).collect()))
            .collect::<Result<_, _>>()
            .map_err(|e| GraphDBError::QueryError(format!("Failed to read query result: {e}")))?;

        Span::current().record(COGNEE_DB_ROW_COUNT, rows.len() as i64);
        Ok(rows)
    }

    /// Convert lbug::Value to serde_json::Value
    /// Convert lbug::Value to serde_json::Value
    fn lbug_value_to_json(value: LbugValue) -> serde_json::Value {
        use LbugValue::*;
        match value {
            Null(_) => serde_json::Value::Null,
            Json(v) => v,
            Bool(b) => serde_json::Value::Bool(b),
            Int8(i) => json!(i),
            Int16(i) => json!(i),
            Int32(i) => json!(i),
            Int64(i) => json!(i),
            UInt8(i) => json!(i),
            UInt16(i) => json!(i),
            UInt32(i) => json!(i),
            UInt64(i) => json!(i),
            Int128(i) => json!(i.to_string()),
            UUID(u) => json!(u.to_string()),
            Float(f) => json!(f),
            Double(d) => json!(d),
            String(s) => serde_json::Value::String(s),
            Blob(b) => json!(format!("<blob {} bytes>", b.len())),
            Date(d) => json!(d.to_string()),
            Timestamp(ts) => json!(ts.to_string()),
            TimestampTz(ts) => json!(ts.to_string()),
            TimestampNs(ts) => json!(ts.to_string()),
            TimestampMs(ts) => json!(ts.to_string()),
            TimestampSec(ts) => json!(ts.to_string()),
            Interval(interval) => json!(format!("{:?}", interval)),
            InternalID(id) => json!(format!("{:?}", id)),
            Node(node) => {
                let mut obj = serde_json::Map::new();
                obj.insert("id".to_string(), json!(format!("{:?}", node.get_node_id())));
                obj.insert("label".to_string(), json!(node.get_label_name()));
                for (key, val) in node.get_properties() {
                    obj.insert(key.to_string(), Self::lbug_value_to_json(val.clone()));
                }
                serde_json::Value::Object(obj)
            }
            Rel(rel) => {
                let mut obj = serde_json::Map::new();
                obj.insert("label".to_string(), json!(rel.get_label_name()));
                for (key, val) in rel.get_properties() {
                    obj.insert(key.to_string(), Self::lbug_value_to_json(val.clone()));
                }
                serde_json::Value::Object(obj)
            }
            List(_, list) | Array(_, list) => {
                let arr: Vec<serde_json::Value> = list
                    .iter()
                    .map(|v| Self::lbug_value_to_json(v.clone()))
                    .collect();
                serde_json::Value::Array(arr)
            }
            Struct(fields) => {
                let mut obj = serde_json::Map::new();
                for (key, val) in fields {
                    obj.insert(key.clone(), Self::lbug_value_to_json(val.clone()));
                }
                serde_json::Value::Object(obj)
            }
            Map(_, pairs) => {
                let mut obj = serde_json::Map::new();
                for (i, (k, v)) in pairs.iter().enumerate() {
                    obj.insert(format!("key_{i}"), Self::lbug_value_to_json(k.clone()));
                    obj.insert(format!("val_{i}"), Self::lbug_value_to_json(v.clone()));
                }
                serde_json::Value::Object(obj)
            }
            Union { types, value } => {
                let mut obj = serde_json::Map::new();
                obj.insert("union_type_count".to_string(), json!(types.len()));
                obj.insert(
                    "value".to_string(),
                    Self::lbug_value_to_json((*value).clone()),
                );
                serde_json::Value::Object(obj)
            }
            Decimal(d) => json!(d.to_string()),
            RecursiveRel { nodes, rels } => {
                let mut obj = serde_json::Map::new();
                obj.insert("nodes".to_string(), json!(nodes.len()));
                obj.insert("rels".to_string(), json!(rels.len()));
                serde_json::Value::Object(obj)
            }
        }
    }
    /// Build a node properties JSON string from a serializable object.
    ///
    /// Extracts core fields (id, name, type) and serializes remaining fields
    /// as a JSON properties string.
    ///
    /// `created_at` / `updated_at` are copied into the dedicated `TIMESTAMP`
    /// columns **and left in the properties blob**, mirroring Python's
    /// `add_nodes` (`ladybug/adapter.py:1120-1141`), which pops only
    /// `id`/`name`/`type` (plus the provenance columns Rust does not have) before
    /// `json.dumps`. That is not redundancy: the columns record *when this write
    /// happened*, while the blob preserves the `DataPoint`'s own epoch-ms
    /// `created_at`, which is the only thing [`GraphDBTrait::get_graph_data`]
    /// returns — and therefore the only source for the visualization's
    /// `t_created` / Memory-tab timeline.
    fn serialize_to_node_props(&self, node: &serde_json::Value) -> GraphDBResult<NodeProperties> {
        let mut props = if let serde_json::Value::Object(map) = node.clone() {
            map
        } else {
            return Err(GraphDBError::DatabaseError(
                "Expected JSON object".to_string(),
            ));
        };

        let created_at = parse_audit_timestamp(props.get("created_at")).unwrap_or_else(Utc::now);
        let updated_at = parse_audit_timestamp(props.get("updated_at")).unwrap_or_else(Utc::now);

        let id = props
            .get("id")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();

        let name = props
            .remove("name")
            .and_then(|v| v.as_str().map(String::from))
            .unwrap_or_default();

        // Accept both "type" (DataPoint via #[serde(rename = "type")]) and
        // "data_type" (plain structs used in tests and older code).
        let node_type = props
            .get("type")
            .or_else(|| props.get("data_type"))
            .and_then(|v| v.as_str())
            .unwrap_or("Unknown")
            .to_string();

        props.remove("id");
        props.remove("type");
        props.remove("data_type");

        // Strip control characters from LLM-produced string values before
        // persisting, so the JSON round-trip through Ladybug stays clean.
        let mut props_value = serde_json::Value::Object(props);
        sanitize_json_value(&mut props_value);

        let properties_json =
            serde_json::to_string(&props_value).map_err(GraphDBError::SerializationError)?;

        Ok(NodeProperties {
            id,
            name,
            node_type,
            created_at,
            updated_at,
            properties: properties_json,
        })
    }

    /// Parse a node from query results.
    ///
    fn parse_node_data(&self, mut data: NodeData) -> GraphDBResult<NodeData> {
        if let Some(props_value) = data.remove("properties")
            && let Some(props_str) = props_value.as_str()
        {
            let clean = sanitize_json_control_chars(props_str);
            let additional_props: HashMap<Cow<'static, str>, serde_json::Value> =
                serde_json::from_str(&clean).map_err(GraphDBError::SerializationError)?;
            data.extend(additional_props);
        }
        Ok(data)
    }

    /// Check if a node matches property filters.
    ///
    /// This method checks if a node matches the given attribute filters.
    /// Core fields (id, name, type) are already filtered in the query,
    /// so this method only checks additional property fields.
    ///
    /// # Arguments
    /// * `node` - The parsed node data to check
    /// * `filters` - HashMap of attribute filters (key -> list of values)
    ///
    /// # Returns
    /// `true` if the node matches all property filters, `false` otherwise
    ///
    fn matches_property_filters(
        &self,
        node: &NodeData,
        filters: &HashMap<Cow<'static, str>, Vec<serde_json::Value>>,
    ) -> bool {
        for (attr, values) in filters {
            // Skip core fields - already filtered in query
            if matches!(attr.as_ref(), "id" | "name" | "type") {
                continue;
            }

            // Check if node has this property and if it matches any value
            if let Some(node_value) = node.get(attr.as_ref()) {
                if !values.iter().any(|filter_value| node_value == filter_value) {
                    return false;
                }
            } else {
                // Property not present = doesn't match filter
                return false;
            }
        }
        true
    }

    /// A [`WindowTimestamp`](crate::WindowTimestamp) from an `(id,
    /// properties)` column pair of a `Timestamp` row; `Ok(None)` when the id
    /// is missing or the node carries no integer `time_at`.
    fn window_timestamp_from_columns(
        id: Option<&serde_json::Value>,
        properties: Option<&serde_json::Value>,
    ) -> GraphDBResult<Option<crate::WindowTimestamp>> {
        let Some(id) = id.and_then(|v| v.as_str()) else {
            return Ok(None);
        };
        let props: NodeData = match properties.and_then(|v| v.as_str()) {
            Some(raw) => serde_json::from_str(&sanitize_json_control_chars(raw))
                .map_err(GraphDBError::SerializationError)?,
            None => NodeData::new(),
        };
        Ok(crate::WindowTimestamp::from_properties(id, &props))
    }

    fn escape_cypher_string(value: &str) -> String {
        value.replace('\\', "\\\\").replace('\'', "\\'")
    }

    /// Render values as an escaped, quoted, comma-joined Cypher list body for
    /// use inside `WHERE x IN [ ... ]`.
    ///
    /// The engine takes no bound parameters, so every batched read inlines its
    /// key set. Centralising the escaping here keeps those call sites from
    /// re-deriving the same `\\` / `'` transform by hand.
    fn cypher_id_list<'a, I>(values: I) -> String
    where
        I: IntoIterator<Item = &'a str>,
    {
        values
            .into_iter()
            .map(|v| format!("'{}'", Self::escape_cypher_string(v)))
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// The [`LEARNED_NODE_PROPERTIES`](crate::LEARNED_NODE_PROPERTIES) the
    /// stored nodes among `ids` hold, by id (Python
    /// `_stored_learned_node_properties`). A node that holds none is left out.
    ///
    /// Read by the node writes before their `SET n.properties = <blob>`, which
    /// replaces the whole blob, so a re-add keeps what `improve()` learned (see
    /// [`crate::learned_properties`]). A failed read fails the write rather
    /// than let it reset those values silently.
    fn stored_learned_node_properties<'a>(
        &self,
        ids: impl IntoIterator<Item = &'a str>,
    ) -> GraphDBResult<HashMap<String, serde_json::Map<String, Value>>> {
        let list = Self::cypher_id_list(ids);
        if list.is_empty() {
            return Ok(HashMap::new());
        }
        let rows = self.execute_query(&format!(
            "MATCH (n:Node) WHERE n.id IN [{list}] RETURN n.id AS id, n.properties AS properties"
        ))?;
        let mut stored = HashMap::new();
        for row in rows {
            let (Some(id), Some(raw)) = (
                row.first().and_then(Value::as_str),
                row.get(1).and_then(Value::as_str),
            ) else {
                continue;
            };
            let learned = crate::learned_properties::learned_of_json(
                &sanitize_json_control_chars(raw),
                crate::LEARNED_NODE_PROPERTIES,
            );
            if !learned.is_empty() {
                stored.insert(id.to_string(), learned);
            }
        }
        Ok(stored)
    }

    /// The stored property maps of the edges among `keys`, by
    /// `(source, target, relationship)`; keys no edge has are left out, and
    /// an edge whose blob does not parse reads as an empty map.
    ///
    /// One `UNWIND … MATCH` per [`Self::EDGE_KEYS_PER_READ`] keys, each
    /// endpoint bound by its primary key as Python's
    /// `_stored_learned_edge_properties` binds them.
    fn stored_edge_properties(
        &self,
        keys: &[(&str, &str, &str)],
    ) -> GraphDBResult<HashMap<crate::EdgeKey, serde_json::Map<String, Value>>> {
        let mut stored = HashMap::new();
        for chunk in keys.chunks(Self::EDGE_KEYS_PER_READ) {
            let items = chunk
                .iter()
                .map(|(source, target, relationship)| {
                    format!(
                        "{{from_id:'{}', to_id:'{}', relationship_name:'{}'}}",
                        Self::escape_cypher_string(source),
                        Self::escape_cypher_string(target),
                        Self::escape_cypher_string(relationship),
                    )
                })
                .collect::<Vec<_>>()
                .join(", ");
            let rows = self.execute_query(&format!(
                "UNWIND [{items}] AS edge \
                 MATCH (a:Node {{id: edge.from_id}})\
                       -[r:EDGE {{relationship_name: edge.relationship_name}}]->\
                       (b:Node {{id: edge.to_id}}) \
                 RETURN a.id AS source, b.id AS target, \
                        r.relationship_name AS relationship, r.properties AS properties"
            ))?;
            for row in rows {
                let (Some(source), Some(target), Some(relationship)) = (
                    row.first().and_then(Value::as_str),
                    row.get(1).and_then(Value::as_str),
                    row.get(2).and_then(Value::as_str),
                ) else {
                    continue;
                };
                let properties = row
                    .get(3)
                    .and_then(Value::as_str)
                    .and_then(|raw| {
                        serde_json::from_str::<serde_json::Map<String, Value>>(
                            &sanitize_json_control_chars(raw),
                        )
                        .ok()
                    })
                    .unwrap_or_default();
                stored.insert(
                    (
                        source.to_string(),
                        target.to_string(),
                        relationship.to_string(),
                    ),
                    properties,
                );
            }
        }
        Ok(stored)
    }

    /// `properties_json` (an edge blob about to be written to the edges with
    /// `key`) with the [`LEARNED_EDGE_PROPERTIES`](crate::LEARNED_EDGE_PROPERTIES)
    /// the stored edge holds kept.
    fn edge_blob_keeping_learned(
        stored: &HashMap<crate::EdgeKey, serde_json::Map<String, Value>>,
        key: (&str, &str, &str),
        properties_json: String,
    ) -> GraphDBResult<String> {
        let Some(properties) =
            stored.get(&(key.0.to_string(), key.1.to_string(), key.2.to_string()))
        else {
            return Ok(properties_json);
        };
        let learned =
            crate::learned_properties::learned_of(properties, crate::LEARNED_EDGE_PROPERTIES);
        crate::learned_properties::with_learned_json(&properties_json, &learned)
            .map_err(GraphDBError::SerializationError)
    }

    /// Edge keys per [`Self::stored_edge_properties`] statement, the batch
    /// size of the writes it serves.
    const EDGE_KEYS_PER_READ: usize = 500;

    /// Build a [`NodeData`] from one row of the standard four-column node
    /// projection (`id`, `name`, `type`, `properties`).
    ///
    /// Returns `Ok(None)` for a short row, matching the `row.len() >=
    /// NODE_QUERY_COLUMN_COUNT` guard the per-row readers use.
    fn node_data_from_row(&self, row: &[serde_json::Value]) -> GraphDBResult<Option<NodeData>> {
        if row.len() < Self::NODE_QUERY_COLUMN_COUNT {
            return Ok(None);
        }
        let mut node_data = NodeData::new();
        if let Some(id_str) = row[0].as_str() {
            node_data.insert(Cow::Borrowed("id"), json!(id_str));
        }
        if let Some(name_str) = row[1].as_str() {
            node_data.insert(Cow::Borrowed("name"), json!(name_str));
        }
        if let Some(type_str) = row[2].as_str() {
            node_data.insert(Cow::Borrowed("type"), json!(type_str));
        }
        if let Some(props_str) = row[3].as_str() {
            node_data.insert(Cow::Borrowed("properties"), json!(props_str));
        }
        Ok(Some(self.parse_node_data(node_data)?))
    }

    fn upsert_node_with_conn(
        &self,
        conn: &Connection,
        props: &NodeProperties,
    ) -> GraphDBResult<()> {
        let id = Self::escape_cypher_string(&props.id);
        let name = Self::escape_cypher_string(&props.name);
        let node_type = Self::escape_cypher_string(&props.node_type);
        let properties = Self::escape_cypher_string(&props.properties);
        let created_at_str = props.created_at.format("%Y-%m-%d %H:%M:%S%.6f").to_string();
        let updated_at_str = props.updated_at.format("%Y-%m-%d %H:%M:%S%.6f").to_string();

        let exists_query = format!("MATCH (n:Node) WHERE n.id = '{id}' RETURN COUNT(n) AS count");
        // An unreadable count row is an error, not "absent": treating it as
        // absent would write a duplicate.
        let first_row = conn
            .query(&exists_query)
            .map_err(|e| GraphDBError::NodeError(format!("Failed to check node existence: {e}")))?
            .next()
            .transpose()
            .map_err(|e| GraphDBError::NodeError(format!("Failed to read node existence: {e}")))?;
        let exists = first_row
            .and_then(|row| row.into_iter().next())
            .and_then(|value| match value {
                LbugValue::Int64(count) => Some(count > 0),
                LbugValue::Int32(count) => Some(count > 0),
                LbugValue::UInt64(count) => Some(count > 0),
                LbugValue::UInt32(count) => Some(count > 0),
                _ => None,
            })
            .unwrap_or(false);

        let query = if exists {
            format!(
                r#"MATCH (n:Node) WHERE n.id = '{id}'
SET n.name = '{name}',
    n.type = '{node_type}',
    n.updated_at = timestamp('{updated_at_str}'),
    n.properties = '{properties}'"#
            )
        } else {
            format!(
                r#"CREATE (:Node {{
    id: '{id}',
    name: '{name}',
    type: '{node_type}',
    created_at: timestamp('{created_at_str}'),
    updated_at: timestamp('{updated_at_str}'),
    properties: '{properties}'
}})"#
            )
        };

        conn.query(&query).map_err(|e| {
            GraphDBError::NodeError(format!("Failed to upsert node '{}': {e}", props.id))
        })?;

        Ok(())
    }

    fn serialize_edge_properties(
        &self,
        properties: Option<HashMap<Cow<'static, str>, serde_json::Value>>,
    ) -> GraphDBResult<String> {
        if let Some(props) = properties {
            let mut val = serde_json::to_value(&props).map_err(GraphDBError::SerializationError)?;
            sanitize_json_value(&mut val);
            serde_json::to_string(&val).map_err(GraphDBError::SerializationError)
        } else {
            Ok("{}".to_string())
        }
    }

    fn upsert_edge_with_conn(
        &self,
        conn: &Connection,
        source_id: &str,
        target_id: &str,
        relationship_name: &str,
        properties_json: &str,
        updated_at: DateTime<Utc>,
    ) -> GraphDBResult<()> {
        let source_id = Self::escape_cypher_string(source_id);
        let target_id = Self::escape_cypher_string(target_id);
        let relationship_name = Self::escape_cypher_string(relationship_name);
        let properties_json = Self::escape_cypher_string(properties_json);
        let timestamp_str = updated_at.format("%Y-%m-%d %H:%M:%S%.6f").to_string();

        let exists_query = format!(
            "MATCH (a:Node)-[r:EDGE]->(b:Node) WHERE a.id = '{source_id}' AND b.id = '{target_id}' AND r.relationship_name = '{relationship_name}' RETURN COUNT(r) AS count"
        );
        // An unreadable count row is an error, not "absent": treating it as
        // absent would write a duplicate.
        let first_row = conn
            .query(&exists_query)
            .map_err(|e| GraphDBError::EdgeError(format!("Failed to check edge existence: {e}")))?
            .next()
            .transpose()
            .map_err(|e| GraphDBError::EdgeError(format!("Failed to read edge existence: {e}")))?;
        let exists = first_row
            .and_then(|row| row.into_iter().next())
            .and_then(|value| match value {
                LbugValue::Int64(count) => Some(count > 0),
                LbugValue::Int32(count) => Some(count > 0),
                LbugValue::UInt64(count) => Some(count > 0),
                LbugValue::UInt32(count) => Some(count > 0),
                _ => None,
            })
            .unwrap_or(false);

        let query = if exists {
            format!(
                r#"MATCH (a:Node)-[r:EDGE]->(b:Node)
WHERE a.id = '{source_id}' AND b.id = '{target_id}' AND r.relationship_name = '{relationship_name}'
SET r.updated_at = timestamp('{timestamp_str}'),
    r.properties = '{properties_json}'"#
            )
        } else {
            format!(
                r#"MATCH (a:Node {{id: '{source_id}'}}), (b:Node {{id: '{target_id}'}})
CREATE (a)-[:EDGE {{
    relationship_name: '{relationship_name}',
    created_at: timestamp('{timestamp_str}'),
    updated_at: timestamp('{timestamp_str}'),
    properties: '{properties_json}'
}}]->(b)"#
            )
        };

        conn.query(&query).map_err(|e| {
            GraphDBError::EdgeError(format!(
                "Failed to upsert edge {source_id} -[{relationship_name}]-> {target_id}: {e}"
            ))
        })?;

        Ok(())
    }
}

/// Helper struct for node properties extracted from DataPoint
struct NodeProperties {
    id: String,
    name: String,
    node_type: String,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
    properties: String, // JSON-encoded
}

#[async_trait]
impl GraphDBTrait for LadybugAdapter {
    async fn initialize(&self) -> GraphDBResult<()> {
        let db = self.db()?;
        let conn = Connection::new(&db).map_err(|e| {
            GraphDBError::ConnectionError(format!("Failed to create connection: {e}"))
        })?;

        // No `INSTALL json` / `LOAD EXTENSION json` here, on purpose.
        //
        // Nothing in this repo issues a ladybug JSON query: node and edge
        // properties are a plain `STRING` column (see the DDL below) and JSON is
        // parsed on the Rust side via `serde_json` (`lbug_value_to_json`). The
        // pair used to be run here "optionally", with both errors discarded.
        //
        // `INSTALL` fetches the extension over *plaintext HTTP* from
        // extension.ladybugdb.com and `LOAD EXTENSION` then dlopens the result,
        // so the two statements bought us an unconditional network round-trip on
        // every first `initialize()` — cached under `$HOME/.lbug`, which CI never
        // caches, and bounded only by a ~300s connect timeout — plus an MITM
        // code-execution path, in exchange for a capability we never use. On a
        // cold runner that stall is invisible: nothing here is instrumented, so
        // it looks like a hung warm-up. It also contradicts this project's
        // offline/edge target, where first-call network access is a defect.
        //
        // If a JSON query is ever genuinely needed, statically link the
        // extension rather than downloading it at runtime.

        // Create Node table
        let create_node_table = r#"
            CREATE NODE TABLE IF NOT EXISTS Node(
                id STRING PRIMARY KEY,
                name STRING,
                type STRING,
                created_at TIMESTAMP,
                updated_at TIMESTAMP,
                properties STRING
            )
        "#;

        conn.query(create_node_table).map_err(|e| {
            GraphDBError::InitializationError(format!("Failed to create Node table: {e}"))
        })?;

        // Create Edge relationship table
        let create_edge_table = r#"
            CREATE REL TABLE IF NOT EXISTS EDGE(
                FROM Node TO Node,
                relationship_name STRING,
                created_at TIMESTAMP,
                updated_at TIMESTAMP,
                properties STRING
            )
        "#;

        conn.query(create_edge_table).map_err(|e| {
            GraphDBError::InitializationError(format!("Failed to create EDGE table: {e}"))
        })?;

        Ok(())
    }

    /// Delegates to the inherent [`LadybugAdapter::close`], so a caller holding
    /// an `Arc<dyn GraphDBTrait>` (which is what `ComponentManager` and the HTTP
    /// server's `AppState` hold) can release the WAL and the file lock without
    /// downcasting.
    async fn close(&self) -> GraphDBResult<()> {
        LadybugAdapter::close(self).await
    }

    fn store_paths(&self) -> Vec<std::path::PathBuf> {
        // Poisoned or closed: nothing this adapter can still be asked about.
        let Ok(guard) = self.db.read() else {
            return Vec::new();
        };
        guard
            .as_ref()
            .and_then(|db| db.claim.as_ref())
            .map(|claim| claim.path().to_path_buf())
            .into_iter()
            .collect()
    }

    /// Delegates to the inherent [`LadybugAdapter::flush`], so a pipeline holding
    /// an `Arc<dyn GraphDBTrait>` can checkpoint the WAL at a quiet point without
    /// downcasting — and without closing the store it is still using.
    async fn flush(&self) -> GraphDBResult<bool> {
        LadybugAdapter::flush(self).await
    }

    async fn is_empty(&self) -> GraphDBResult<bool> {
        let results = self.execute_query("MATCH (n:Node) RETURN COUNT(n) AS count")?;

        // Parse the count from results
        if let Some(first_row) = results.first()
            && let Some(count_value) = first_row.first()
            && let Some(count) = count_value.as_i64()
        {
            return Ok(count == 0);
        }

        // If we can't parse, assume empty (safe default)
        Ok(true)
    }

    async fn query(
        &self,
        query: &str,
        params: Option<HashMap<Cow<'static, str>, serde_json::Value>>,
    ) -> GraphDBResult<Vec<Vec<serde_json::Value>>> {
        // Ladybug doesn't support parameterized queries
        if params.is_some() {
            return Err(GraphDBError::QueryError(
                "Ladybug adapter does not support parameterized queries".to_string(),
            ));
        }
        self.execute_query(query)
    }

    async fn query_read_only(
        &self,
        query: &str,
        params: Option<HashMap<Cow<'static, str>, serde_json::Value>>,
    ) -> GraphDBResult<Vec<Vec<serde_json::Value>>> {
        if params.is_some() {
            return Err(GraphDBError::QueryError(
                "Ladybug adapter does not support parameterized queries".to_string(),
            ));
        }
        self.execute_read_only_query(query)
    }

    async fn delete_graph(&self) -> GraphDBResult<()> {
        // Two destructive statements that must not interleave with a concurrent
        // upsert, and the last write path here that was not taking the lock.
        let _write_guard = self.write_lock.lock().await;
        let db = self.db()?;
        let conn = Connection::new(&db).map_err(|e| {
            GraphDBError::ConnectionError(format!("Failed to create connection: {e}"))
        })?;

        // Delete all edges first
        conn.query("MATCH (a:Node)-[r:EDGE]->(b:Node) DELETE r")
            .map_err(|e| GraphDBError::QueryError(format!("Failed to delete edges: {e}")))?;

        // Delete all nodes
        conn.query("MATCH (n:Node) DELETE n")
            .map_err(|e| GraphDBError::QueryError(format!("Failed to delete nodes: {e}")))?;

        Ok(())
    }

    async fn has_node(&self, node_id: &str) -> GraphDBResult<bool> {
        let query = format!(
            "MATCH (n:Node) WHERE n.id = '{}' RETURN COUNT(n) AS count",
            node_id.replace('\\', "\\\\").replace('\'', "\\'")
        );

        let results = self.execute_query(&query)?;

        // Parse the count from results
        if let Some(first_row) = results.first()
            && let Some(count_value) = first_row.first()
            && let Some(count) = count_value.as_i64()
        {
            return Ok(count > 0);
        }

        Ok(false)
    }

    async fn add_node_raw(&self, node: Value) -> GraphDBResult<()> {
        let mut props = self.serialize_to_node_props(&node)?;
        let _write_guard = self.write_lock.lock().await;
        // The update replaces the whole blob: keep what `improve()` learned.
        if let Some(learned) = self
            .stored_learned_node_properties([props.id.as_str()])?
            .get(&props.id)
        {
            props.properties =
                crate::learned_properties::with_learned_json(&props.properties, learned)
                    .map_err(GraphDBError::SerializationError)?;
        }
        let db = self.db()?;
        let conn = Connection::new(&db).map_err(|e| {
            GraphDBError::ConnectionError(format!("Failed to create connection: {e}"))
        })?;

        self.upsert_node_with_conn(&conn, &props)
    }

    async fn add_nodes_raw(&self, nodes: Vec<Value>) -> GraphDBResult<()> {
        // Batch insert optimization: process nodes in chunks to avoid
        // query size limits and improve performance
        const BATCH_SIZE: usize = 500;

        if nodes.is_empty() {
            return Ok(());
        }

        let _write_guard = self.write_lock.lock().await;

        let db = self.db()?;
        let conn = Connection::new(&db).map_err(|e| {
            GraphDBError::ConnectionError(format!("Failed to create connection: {e}"))
        })?;

        // One row per id before batching — see `crate::dedup`. lbug 0.14.1
        // mishandled an id repeated inside a single `UNWIND … MERGE` that sets
        // two or more columns: the repeated row was written onto the node at
        // the first row offset, so writing `[person, timestamp, person]`
        // EntityTypes turned an Entity into an EntityType. lbug 0.23 no longer
        // does that (the canary that asserted the bug went with the bump); the
        // dedup stays because it, not the engine, defines which occurrence wins.
        //
        // Each surviving id takes everything from its last occurrence and the
        // `created_at` column from its first — the column is set only `ON
        // CREATE`, so that is what the same MERGEs issued one by one leave.
        // Deduplicating on the raw id (what `serialize_to_node_props` keys on)
        // before serializing means a duplicate is never serialized, and only
        // one batch of rows is serialized at a time.
        let survivors = crate::dedup::first_and_last_occurrence(
            nodes
                .iter()
                .map(|node| node.get("id").and_then(Value::as_str).unwrap_or("")),
        );

        // Process in batches. Each batch is a single `UNWIND … MERGE` query
        // (mirrors the Python Ladybug adapter) instead of a per-node
        // exists-check + CREATE/SET — one round-trip per batch, and MERGE makes
        // it idempotent without the extra COUNT query.
        for chunk in survivors.chunks(BATCH_SIZE) {
            let mut rows = Vec::with_capacity(chunk.len());
            for &(first, last) in chunk {
                let mut p = self.serialize_to_node_props(&nodes[last])?;
                if first != last {
                    p.created_at = parse_audit_timestamp(nodes[first].get("created_at"))
                        .unwrap_or_else(Utc::now);
                }
                rows.push(p);
            }
            // `ON MATCH` replaces the whole blob: carry the stored learned
            // properties into it (see `crate::learned_properties`).
            let stored = self.stored_learned_node_properties(rows.iter().map(|p| p.id.as_str()))?;
            let mut items = Vec::with_capacity(rows.len());
            for mut p in rows {
                if let Some(learned) = stored.get(&p.id) {
                    p.properties =
                        crate::learned_properties::with_learned_json(&p.properties, learned)
                            .map_err(GraphDBError::SerializationError)?;
                }
                items.push(format!(
                    "{{id:'{}', name:'{}', type:'{}', properties:'{}', created_at:'{}', updated_at:'{}'}}",
                    Self::escape_cypher_string(&p.id),
                    Self::escape_cypher_string(&p.name),
                    Self::escape_cypher_string(&p.node_type),
                    Self::escape_cypher_string(&p.properties),
                    p.created_at.format("%Y-%m-%d %H:%M:%S%.6f"),
                    p.updated_at.format("%Y-%m-%d %H:%M:%S%.6f"),
                ));
            }
            let query = format!(
                "UNWIND [{}] AS node \
                 MERGE (n:Node {{id: node.id}}) \
                 ON CREATE SET n.name = node.name, n.type = node.type, \
                     n.created_at = timestamp(node.created_at), \
                     n.updated_at = timestamp(node.updated_at), n.properties = node.properties \
                 ON MATCH SET n.name = node.name, n.type = node.type, \
                     n.updated_at = timestamp(node.updated_at), n.properties = node.properties",
                items.join(", ")
            );
            conn.query(&query).map_err(|e| {
                GraphDBError::NodeError(format!(
                    "Failed to batch-upsert {} nodes: {e}",
                    chunk.len()
                ))
            })?;
        }

        Ok(())
    }

    async fn delete_node(&self, node_id: &str) -> GraphDBResult<()> {
        // `DETACH DELETE` is a write, so it serializes on the same lock as the
        // node/edge upserts. Without it a delete could interleave with a
        // concurrent upsert despite the adapter's write-serialization intent.
        let _write_guard = self.write_lock.lock().await;
        let db = self.db()?;
        let conn = Connection::new(&db).map_err(|e| {
            GraphDBError::ConnectionError(format!("Failed to create connection: {e}"))
        })?;

        let query = format!(
            "MATCH (n:Node) WHERE n.id = '{}' DETACH DELETE n",
            node_id.replace('\\', "\\\\").replace('\'', "\\'")
        );

        conn.query(&query)
            .map_err(|e| GraphDBError::NodeError(format!("Failed to delete node: {e}")))?;

        Ok(())
    }

    /// Batched delete: one `DETACH DELETE` per 500 ids instead of one per id.
    ///
    /// Matters on the delete path, which calls this with whole orphan sets
    /// (`cognee-delete`'s artifact sweep). The write lock is taken once for the
    /// whole call, and `DETACH DELETE` keeps its per-node cascade semantics —
    /// the only change is how many statements carry them.
    async fn delete_nodes(&self, node_ids: &[String]) -> GraphDBResult<()> {
        if node_ids.is_empty() {
            return Ok(());
        }

        let _write_guard = self.write_lock.lock().await;
        let db = self.db()?;
        let conn = Connection::new(&db).map_err(|e| {
            GraphDBError::ConnectionError(format!("Failed to create connection: {e}"))
        })?;

        const BATCH_SIZE: usize = 500;
        for chunk in node_ids.chunks(BATCH_SIZE) {
            let query = format!(
                "MATCH (n:Node) WHERE n.id IN [{}] DETACH DELETE n",
                Self::cypher_id_list(chunk.iter().map(String::as_str)),
            );
            conn.query(&query).map_err(|e| {
                GraphDBError::NodeError(format!("Failed to delete {} nodes: {e}", chunk.len()))
            })?;
        }

        Ok(())
    }

    async fn get_node(&self, node_id: &str) -> GraphDBResult<Option<NodeData>> {
        let query = format!(
            "MATCH (n:Node) WHERE n.id = '{}' RETURN n.id AS id, n.name AS name, n.type AS type, n.properties AS properties",
            node_id.replace('\\', "\\\\").replace('\'', "\\'")
        );

        let results = self.execute_query(&query)?;

        // Parse the first row if it exists
        if let Some(row) = results.first()
            && row.len() >= 4
        {
            let mut node_data = NodeData::new();
            if let Some(id_str) = row[0].as_str() {
                node_data.insert(Cow::Borrowed("id"), json!(id_str));
            }
            if let Some(name_str) = row[1].as_str() {
                node_data.insert(Cow::Borrowed("name"), json!(name_str));
            }
            if let Some(type_str) = row[2].as_str() {
                node_data.insert(Cow::Borrowed("type"), json!(type_str));
            }
            if let Some(props_str) = row[3].as_str() {
                node_data.insert(Cow::Borrowed("properties"), json!(props_str));
            }
            return Ok(Some(self.parse_node_data(node_data)?));
        }

        Ok(None)
    }

    /// Batched node fetch: one query per 500 ids instead of one per id.
    ///
    /// Ids absent from storage are simply missing from the result, which is
    /// the same contract the per-id loop had (it dropped `None`s).
    ///
    /// Two properties the per-id loop happened to have and this does **not**:
    /// rows come back in engine order rather than `node_ids` order, and a
    /// repeated id yields one row instead of one per occurrence. Neither is
    /// promised by [`GraphDBTrait::get_nodes`] — the Postgres adapter has
    /// always answered with a single set-based `IN` query — so callers must key
    /// results by each row's own `id` rather than zip them against the input.
    async fn get_nodes(&self, node_ids: &[String]) -> GraphDBResult<Vec<NodeData>> {
        if node_ids.is_empty() {
            return Ok(Vec::new());
        }

        const BATCH_SIZE: usize = 500;
        let mut nodes = Vec::with_capacity(node_ids.len());

        for chunk in node_ids.chunks(BATCH_SIZE) {
            let query = format!(
                "MATCH (n:Node) WHERE n.id IN [{}] \
                 RETURN n.id AS id, n.name AS name, n.type AS type, n.properties AS properties",
                Self::cypher_id_list(chunk.iter().map(String::as_str)),
            );
            let rows = self.execute_query(&query)?;
            for row in &rows {
                if let Some(node) = self.node_data_from_row(row)? {
                    nodes.push(node);
                }
            }
        }

        Ok(nodes)
    }

    async fn has_edge(
        &self,
        source_id: &str,
        target_id: &str,
        relationship_name: &str,
    ) -> GraphDBResult<bool> {
        let query = format!(
            "MATCH (a:Node)-[r:EDGE]->(b:Node) WHERE a.id = '{}' AND b.id = '{}' AND r.relationship_name = '{}' RETURN COUNT(r) AS count",
            source_id.replace('\\', "\\\\").replace('\'', "\\'"),
            target_id.replace('\\', "\\\\").replace('\'', "\\'"),
            relationship_name.replace('\\', "\\\\").replace('\'', "\\'")
        );

        let results = self.execute_query(&query)?;

        // Parse the count from results
        if let Some(first_row) = results.first()
            && let Some(count_value) = first_row.first()
            && let Some(count) = count_value.as_i64()
        {
            return Ok(count > 0);
        }

        Ok(false)
    }

    /// Batched existence check: one query per 500 candidates instead of one
    /// per edge.
    ///
    /// This is the read-side counterpart of the Postgres adapter's
    /// `unnest(...)` + `EXISTS` fix (`pg_graph_adapter::has_edges`), and it is
    /// what makes the pre-write dedup check on the cognify path
    /// (`retrieve_existing_edges` → this method) stop scaling its round-trip
    /// count with the extracted edge count.
    ///
    /// The engine accepts no bound parameters, so the three key columns go in
    /// as inlined `IN` lists. That matches a *superset* — every stored edge
    /// whose source, target and relationship each appear somewhere in the
    /// candidate batch, including cross-products that were never candidates —
    /// so the exact triples are intersected in Rust afterwards. Endpoint ids
    /// are de-duplicated before rendering, since a batch of 500 edges over a
    /// dense entity set typically mentions far fewer distinct nodes.
    ///
    /// Output matches the per-edge loop it replaces (and the Postgres
    /// adapter): the *input* is filtered, so results keep input order and each
    /// edge keeps its properties, which are not part of the lookup key. A
    /// repeated candidate triple is therefore still reported once per
    /// occurrence.
    ///
    /// The trade this makes: the superset is the induced subgraph over the
    /// batch's endpoints, so a chunk drawn from a densely connected region can
    /// return more rows than it had candidates. That is bounded by the graph's
    /// actual edge count, not by |sources| × |targets|, and extraction batches
    /// are sparse in practice (distinct entity pairs, one relation each). If a
    /// workload ever inverts that assumption, the fix is a smaller chunk size
    /// rather than a return to per-edge queries.
    async fn has_edges(&self, edges: &[EdgeData]) -> GraphDBResult<Vec<EdgeData>> {
        if edges.is_empty() {
            return Ok(vec![]);
        }

        // Chunked for the same reason `add_edges` chunks: no bound parameters
        // means the whole key set is inlined, so the query string is the limit.
        const BATCH_SIZE: usize = 500;

        let mut existing: HashSet<(String, String, String)> = HashSet::new();

        for chunk in edges.chunks(BATCH_SIZE) {
            let mut sources: Vec<&str> = Vec::with_capacity(chunk.len());
            let mut targets: Vec<&str> = Vec::with_capacity(chunk.len());
            let mut rels: Vec<&str> = Vec::with_capacity(chunk.len());
            let mut seen_source: HashSet<&str> = HashSet::with_capacity(chunk.len());
            let mut seen_target: HashSet<&str> = HashSet::with_capacity(chunk.len());
            let mut seen_rel: HashSet<&str> = HashSet::with_capacity(chunk.len());
            for edge in chunk {
                if seen_source.insert(edge.0.as_str()) {
                    sources.push(edge.0.as_str());
                }
                if seen_target.insert(edge.1.as_str()) {
                    targets.push(edge.1.as_str());
                }
                if seen_rel.insert(edge.2.as_str()) {
                    rels.push(edge.2.as_str());
                }
            }

            let query = format!(
                "MATCH (a:Node)-[r:EDGE]->(b:Node) \
                 WHERE a.id IN [{}] AND b.id IN [{}] AND r.relationship_name IN [{}] \
                 RETURN a.id AS source_id, b.id AS target_id, r.relationship_name AS rel_name",
                Self::cypher_id_list(sources),
                Self::cypher_id_list(targets),
                Self::cypher_id_list(rels),
            );

            let rows = self.execute_query(&query)?;
            for row in &rows {
                if row.len() < 3 {
                    continue;
                }
                if let (Some(source), Some(target), Some(rel)) =
                    (row[0].as_str(), row[1].as_str(), row[2].as_str())
                {
                    existing.insert((source.to_string(), target.to_string(), rel.to_string()));
                }
            }
        }

        // Borrowed view of the owned key set so the filter below does not
        // allocate three `String`s per candidate just to probe the set.
        let existing_refs: HashSet<(&str, &str, &str)> = existing
            .iter()
            .map(|(s, t, r)| (s.as_str(), t.as_str(), r.as_str()))
            .collect();

        let found = edges
            .iter()
            .filter(|e| existing_refs.contains(&(e.0.as_str(), e.1.as_str(), e.2.as_str())))
            .cloned()
            .collect();

        Ok(found)
    }

    /// One `UNWIND … MATCH … DELETE r` per 500 keys (Python's Ladybug
    /// `delete_edge_triples`). `DELETE r`, not `DETACH DELETE`, so only the
    /// matched relationships go and the endpoint nodes stay.
    async fn delete_edge_triples(&self, edges: &[crate::traits::EdgeKey]) -> GraphDBResult<()> {
        if edges.is_empty() {
            return Ok(());
        }

        let _write_guard = self.write_lock.lock().await;
        let db = self.db()?;
        let conn = Connection::new(&db).map_err(|e| {
            GraphDBError::ConnectionError(format!("Failed to create connection: {e}"))
        })?;

        const BATCH_SIZE: usize = 500;
        for chunk in edges.chunks(BATCH_SIZE) {
            let items: Vec<String> = chunk
                .iter()
                .map(|(source, target, relationship)| {
                    format!(
                        "{{s:'{}', t:'{}', rel:'{}'}}",
                        Self::escape_cypher_string(source),
                        Self::escape_cypher_string(target),
                        Self::escape_cypher_string(relationship),
                    )
                })
                .collect();
            let query = format!(
                "UNWIND [{}] AS e \
                 MATCH (a:Node)-[r:EDGE]->(b:Node) \
                 WHERE a.id = e.s AND b.id = e.t AND r.relationship_name = e.rel \
                 DELETE r",
                items.join(", ")
            );
            conn.query(&query).map_err(|e| {
                GraphDBError::EdgeError(format!("Failed to delete {} edges: {e}", chunk.len()))
            })?;
        }

        Ok(())
    }

    async fn add_edge(
        &self,
        source_id: &str,
        target_id: &str,
        relationship_name: &str,
        properties: Option<HashMap<Cow<'static, str>, serde_json::Value>>,
    ) -> GraphDBResult<()> {
        let _write_guard = self.write_lock.lock().await;
        let db = self.db()?;
        let conn = Connection::new(&db).map_err(|e| {
            GraphDBError::ConnectionError(format!("Failed to create connection: {e}"))
        })?;

        let now = Utc::now();
        let key = (source_id, target_id, relationship_name);
        let stored = self.stored_edge_properties(&[key])?;
        let props_json = Self::edge_blob_keeping_learned(
            &stored,
            key,
            self.serialize_edge_properties(properties)?,
        )?;

        self.upsert_edge_with_conn(
            &conn,
            source_id,
            target_id,
            relationship_name,
            &props_json,
            now,
        )
    }

    async fn add_edges(&self, edges: &[EdgeData]) -> GraphDBResult<()> {
        if edges.is_empty() {
            return Ok(());
        }

        let _write_guard = self.write_lock.lock().await;
        let db = self.db()?;
        let conn = Connection::new(&db).map_err(|e| {
            GraphDBError::ConnectionError(format!("Failed to create connection: {e}"))
        })?;

        // One `UNWIND … MATCH … MERGE` query per batch (mirrors the Python
        // Ladybug adapter), replacing the per-edge exists-check + CREATE/SET.
        const BATCH_SIZE: usize = 500;
        let now = Utc::now().format("%Y-%m-%d %H:%M:%S%.6f").to_string();
        // One row per `(source, target, relationship)` before batching — see
        // `crate::dedup`. On lbug 0.14.1 a key repeated inside one
        // `UNWIND … MERGE` aborted the engine (`KU_UNREACHABLE` in
        // csr_node_group.cpp) and failed the whole write; 0.23 accepts it and
        // keeps the last row, but that is engine behavior we do not rely on.
        // The last occurrence wins: `ON MATCH` replaces the properties, and
        // `created_at` is the call's `now` for every row.
        //
        // Keyed on the raw strings, unlike Postgres, which keys on the
        // NUL-sanitized triple because Postgres text drops NULs: Ladybug stores
        // `"r\0x"` and `"rx"` as distinct keys, so they are distinct edges here.
        let survivors = crate::dedup::first_and_last_occurrence(
            edges
                .iter()
                .map(|edge| (edge.0.as_str(), edge.1.as_str(), edge.2.as_str())),
        );
        let edges: Vec<&EdgeData> = survivors.iter().map(|&(_, last)| &edges[last]).collect();
        for chunk in edges.chunks(BATCH_SIZE) {
            // `ON MATCH` replaces the whole blob: carry the stored learned
            // properties into it (see `crate::learned_properties`).
            let keys: Vec<(&str, &str, &str)> = chunk
                .iter()
                .map(|edge| (edge.0.as_str(), edge.1.as_str(), edge.2.as_str()))
                .collect();
            let stored = self.stored_edge_properties(&keys)?;
            let mut items = Vec::with_capacity(chunk.len());
            for edge in chunk {
                let props_json = Self::edge_blob_keeping_learned(
                    &stored,
                    (&edge.0, &edge.1, &edge.2),
                    self.serialize_edge_properties(Some(edge.3.clone()))?,
                )?;
                items.push(format!(
                    "{{from_id:'{}', to_id:'{}', relationship_name:'{}', properties:'{}', created_at:'{now}', updated_at:'{now}'}}",
                    Self::escape_cypher_string(&edge.0),
                    Self::escape_cypher_string(&edge.1),
                    Self::escape_cypher_string(&edge.2),
                    Self::escape_cypher_string(&props_json),
                ));
            }
            let query = format!(
                "UNWIND [{}] AS edge \
                 MATCH (a:Node), (b:Node) WHERE a.id = edge.from_id AND b.id = edge.to_id \
                 MERGE (a)-[r:EDGE {{relationship_name: edge.relationship_name}}]->(b) \
                 ON CREATE SET r.created_at = timestamp(edge.created_at), \
                     r.updated_at = timestamp(edge.updated_at), r.properties = edge.properties \
                 ON MATCH SET r.updated_at = timestamp(edge.updated_at), r.properties = edge.properties",
                items.join(", ")
            );
            conn.query(&query).map_err(|e| {
                GraphDBError::EdgeError(format!(
                    "Failed to batch-upsert {} edges: {e}",
                    chunk.len()
                ))
            })?;
        }
        Ok(())
    }

    async fn get_edges(&self, node_id: &str) -> GraphDBResult<Vec<EdgeData>> {
        let query = format!(
            "MATCH (n:Node)-[r:EDGE]-(m:Node) WHERE n.id = '{}' RETURN n.id AS source_id, m.id AS target_id, r.relationship_name AS rel_name, r.properties AS props",
            node_id.replace('\\', "\\\\").replace('\'', "\\'")
        );

        let results = self.execute_query(&query)?;
        let mut edges = Vec::new();

        // Parse each row into EdgeData
        for row in results {
            if row.len() >= Self::EDGE_QUERY_COLUMN_COUNT {
                let source_id = row[0].as_str().unwrap_or("").to_string();
                let target_id = row[1].as_str().unwrap_or("").to_string();
                let rel_name = row[2].as_str().unwrap_or("").to_string();

                let props = if let Some(props_str) = row[3].as_str() {
                    let clean = sanitize_json_control_chars(props_str);
                    serde_json::from_str::<HashMap<Cow<'static, str>, serde_json::Value>>(&clean)
                        .unwrap_or_default()
                } else {
                    HashMap::new()
                };

                edges.push((source_id, target_id, rel_name, props));
            }
        }

        Ok(edges)
    }

    /// Reads only the two edge columns a point depends on
    /// (`relationship_name`, `properties`), never a node, instead of the
    /// default's full [`GraphDBTrait::get_graph_data`]. The `properties` JSON
    /// is parsed as `get_graph_data` parses it, and Rust decides each edge's
    /// point with [`crate::stored_edge_type_point`], so the answer is the
    /// default's. Cypher does no narrowing: the retrieval text lives inside the
    /// JSON-encoded `properties` string, and matching it there would let the
    /// engine's string semantics, not the point id, decide.
    async fn find_edge_type_points_in_use(
        &self,
        edge_texts: &[String],
    ) -> GraphDBResult<HashSet<uuid::Uuid>> {
        let wanted = crate::edge_type_point_ids(edge_texts);
        if wanted.is_empty() {
            return Ok(HashSet::new());
        }
        let rows = self.execute_query(
            "MATCH (:Node)-[r:EDGE]->(:Node) RETURN r.relationship_name, r.properties",
        )?;
        let points = rows.iter().filter(|row| row.len() >= 2).map(|row| {
            let relationship_name = row[0].as_str().unwrap_or("");
            let properties = row[1]
                .as_str()
                .and_then(|raw| {
                    serde_json::from_str::<HashMap<Cow<'static, str>, serde_json::Value>>(
                        &sanitize_json_control_chars(raw),
                    )
                    .ok()
                })
                .unwrap_or_default();
            crate::stored_edge_type_point(relationship_name, &properties)
        });
        Ok(crate::edge_type_points::points_in_use(&wanted, points))
    }

    /// Two directed matches per 500 ids (the `delete_nodes` batch), one with
    /// the source in the chunk and one with the target in it, instead of the
    /// default's `get_edges` per id or one match with an `OR` across both
    /// endpoints. Every edge comes back in its stored direction, and once: an
    /// edge both matches find (both endpoints asked, a self-loop) or whose
    /// endpoints fall in two chunks is deduplicated by its key.
    async fn get_incident_edges(&self, node_ids: &[String]) -> GraphDBResult<Vec<EdgeData>> {
        const BATCH_SIZE: usize = 500;
        let ids: Vec<&str> = node_ids
            .iter()
            .map(String::as_str)
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect();
        let mut seen: HashSet<crate::EdgeKey> = HashSet::new();
        let mut edges = Vec::new();
        for chunk in ids.chunks(BATCH_SIZE) {
            let list = Self::cypher_id_list(chunk.iter().copied());
            for endpoint in ["a", "b"] {
                let query = format!(
                    "MATCH (a:Node)-[r:EDGE]->(b:Node) WHERE {endpoint}.id IN [{list}] \
                     RETURN a.id, b.id, r.relationship_name, r.properties"
                );
                for row in self.execute_query(&query)? {
                    if row.len() < Self::EDGE_QUERY_COLUMN_COUNT {
                        continue;
                    }
                    let source_id = row[0].as_str().unwrap_or("").to_string();
                    let target_id = row[1].as_str().unwrap_or("").to_string();
                    let rel_name = row[2].as_str().unwrap_or("").to_string();
                    if !seen.insert((source_id.clone(), target_id.clone(), rel_name.clone())) {
                        continue;
                    }
                    let props = row[3]
                        .as_str()
                        .map(|raw| {
                            serde_json::from_str::<HashMap<Cow<'static, str>, serde_json::Value>>(
                                &sanitize_json_control_chars(raw),
                            )
                            .unwrap_or_default()
                        })
                        .unwrap_or_default();
                    edges.push((source_id, target_id, rel_name, props));
                }
            }
        }
        Ok(edges)
    }

    /// The matches of [`Self::get_incident_edges`], returning only the two
    /// columns a retrieval text depends on and folding them into a set per
    /// chunk, so no edge is held beyond its row. The text sits inside the
    /// JSON `properties` string, so each blob is still parsed, as the edge
    /// readers parse it. An edge both matches find adds its text once.
    async fn get_incident_edge_retrieval_texts(
        &self,
        node_ids: &[String],
    ) -> GraphDBResult<Vec<String>> {
        const BATCH_SIZE: usize = 500;
        let ids: Vec<&str> = node_ids
            .iter()
            .map(String::as_str)
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect();
        let mut texts = std::collections::BTreeSet::new();
        for chunk in ids.chunks(BATCH_SIZE) {
            let list = Self::cypher_id_list(chunk.iter().copied());
            for endpoint in ["a", "b"] {
                let query = format!(
                    "MATCH (a:Node)-[r:EDGE]->(b:Node) WHERE {endpoint}.id IN [{list}] \
                     RETURN r.relationship_name, r.properties"
                );
                for row in self.execute_query(&query)? {
                    if row.len() < 2 {
                        continue;
                    }
                    let properties = row[1]
                        .as_str()
                        .map(|raw| {
                            serde_json::from_str::<HashMap<Cow<'static, str>, serde_json::Value>>(
                                &sanitize_json_control_chars(raw),
                            )
                            .unwrap_or_default()
                        })
                        .unwrap_or_default();
                    let text = crate::stored_edge_retrieval_text(
                        row[0].as_str().unwrap_or(""),
                        &properties,
                    );
                    if !text.is_empty() {
                        texts.insert(text);
                    }
                }
            }
        }
        Ok(texts.into_iter().collect())
    }

    async fn get_neighbors(&self, node_id: &str) -> GraphDBResult<Vec<NodeData>> {
        let query = format!(
            "MATCH (n:Node)-[r:EDGE]-(m:Node) WHERE n.id = '{}' RETURN DISTINCT m.id AS id, m.name AS name, m.type AS type, m.properties AS properties",
            node_id.replace('\\', "\\\\").replace('\'', "\\'")
        );

        let results = self.execute_query(&query)?;
        let mut neighbors = Vec::new();

        // Parse each row into NodeData
        for row in results {
            if row.len() >= Self::NODE_QUERY_COLUMN_COUNT {
                let mut node_data = NodeData::new();
                if let Some(id_str) = row[0].as_str() {
                    node_data.insert(Cow::Borrowed("id"), json!(id_str));
                }
                if let Some(name_str) = row[1].as_str() {
                    node_data.insert(Cow::Borrowed("name"), json!(name_str));
                }
                if let Some(type_str) = row[2].as_str() {
                    node_data.insert(Cow::Borrowed("type"), json!(type_str));
                }
                if let Some(props_str) = row[3].as_str() {
                    node_data.insert(Cow::Borrowed("properties"), json!(props_str));
                }
                neighbors.push(self.parse_node_data(node_data)?);
            }
        }

        Ok(neighbors)
    }

    async fn get_connections(
        &self,
        node_id: &str,
    ) -> GraphDBResult<
        Vec<(
            NodeData,
            HashMap<Cow<'static, str>, serde_json::Value>,
            NodeData,
        )>,
    > {
        /// Number of columns expected from query: 4 (source node) + 2 (edge) + 4 (target node) = 10
        const GET_CONNECTIONS_COLUMN_COUNT: usize = 10;

        let query = format!(
            r#"MATCH (n:Node)-[r:EDGE]-(m:Node)
            WHERE n.id = '{}'
            RETURN 
                n.id AS source_id, 
                n.name AS source_name, 
                n.type AS source_type, 
                n.properties AS source_props,
                r.relationship_name AS rel_name,
                r.properties AS rel_props,
                m.id AS target_id,
                m.name AS target_name,
                m.type AS target_type,
                m.properties AS target_props"#,
            node_id.replace('\\', "\\\\").replace('\'', "\\'")
        );

        let results = self.execute_query(&query)?;
        let mut connections = Vec::new();

        for row in results {
            if row.len() >= GET_CONNECTIONS_COLUMN_COUNT {
                // Parse source node
                let mut source_node = NodeData::new();
                if let Some(id) = row[0].as_str() {
                    source_node.insert(Cow::Borrowed("id"), json!(id));
                }
                if let Some(name) = row[1].as_str() {
                    source_node.insert(Cow::Borrowed("name"), json!(name));
                }
                if let Some(node_type) = row[2].as_str() {
                    source_node.insert(Cow::Borrowed("type"), json!(node_type));
                }
                if let Some(props) = row[3].as_str() {
                    source_node.insert(Cow::Borrowed("properties"), json!(props));
                }
                let source_node = self.parse_node_data(source_node)?;

                // Parse edge properties
                let mut edge_props = HashMap::new();
                if let Some(rel_name) = row[4].as_str() {
                    edge_props.insert(Cow::Borrowed("relationship_name"), json!(rel_name));
                }
                if let Some(rel_props_str) = row[5].as_str() {
                    let clean = sanitize_json_control_chars(rel_props_str);
                    let additional_props: HashMap<Cow<'static, str>, serde_json::Value> =
                        serde_json::from_str(&clean).unwrap_or_default();
                    edge_props.extend(additional_props);
                }

                // Parse target node
                let mut target_node = NodeData::new();
                if let Some(id) = row[6].as_str() {
                    target_node.insert(Cow::Borrowed("id"), json!(id));
                }
                if let Some(name) = row[7].as_str() {
                    target_node.insert(Cow::Borrowed("name"), json!(name));
                }
                if let Some(node_type) = row[8].as_str() {
                    target_node.insert(Cow::Borrowed("type"), json!(node_type));
                }
                if let Some(props) = row[9].as_str() {
                    target_node.insert(Cow::Borrowed("properties"), json!(props));
                }
                let target_node = self.parse_node_data(target_node)?;

                connections.push((source_node, edge_props, target_node));
            }
        }

        Ok(connections)
    }

    async fn get_graph_data(&self) -> GraphDBResult<(Vec<GraphNode>, Vec<EdgeData>)> {
        // Get all nodes
        let nodes_query = "MATCH (n:Node) RETURN n.id AS id, n.name AS name, n.type AS type, n.properties AS properties";
        let node_results = self.execute_query(nodes_query)?;

        let mut nodes = Vec::new();
        for row in node_results {
            if row.len() >= Self::NODE_QUERY_COLUMN_COUNT {
                let mut node_data = NodeData::new();
                if let Some(id_str) = row[0].as_str() {
                    node_data.insert(Cow::Borrowed("id"), json!(id_str));
                }
                if let Some(name_str) = row[1].as_str() {
                    node_data.insert(Cow::Borrowed("name"), json!(name_str));
                }
                if let Some(type_str) = row[2].as_str() {
                    node_data.insert(Cow::Borrowed("type"), json!(type_str));
                }
                if let Some(props_str) = row[3].as_str() {
                    node_data.insert(Cow::Borrowed("properties"), json!(props_str));
                }
                let parsed_node = self.parse_node_data(node_data)?;
                if let Some(id_str) = parsed_node.get("id").and_then(|v| v.as_str()) {
                    nodes.push((id_str.to_string(), parsed_node));
                }
            }
        }

        // Get all edges
        let edges_query = "MATCH (a:Node)-[r:EDGE]->(b:Node) RETURN a.id AS source_id, b.id AS target_id, r.relationship_name AS rel_name, r.properties AS props";
        let edge_results = self.execute_query(edges_query)?;

        let mut edges = Vec::new();
        for row in edge_results {
            if row.len() >= Self::EDGE_QUERY_COLUMN_COUNT {
                let source_id = row[0].as_str().unwrap_or("").to_string();
                let target_id = row[1].as_str().unwrap_or("").to_string();
                let rel_name = row[2].as_str().unwrap_or("").to_string();

                let props = if let Some(props_str) = row[3].as_str() {
                    let clean = sanitize_json_control_chars(props_str);
                    serde_json::from_str::<HashMap<Cow<'static, str>, serde_json::Value>>(&clean)
                        .unwrap_or_default()
                } else {
                    HashMap::new()
                };

                edges.push((source_id, target_id, rel_name, props));
            }
        }

        Ok((nodes, edges))
    }

    /// Nodes of `node_type` with exactly one incident edge, without loading
    /// the graph (SDK-2018): the default reads every node and edge through
    /// [`Self::get_graph_data`], twice per Hard delete sweep.
    ///
    /// Only the nodes of `node_type` are matched (the writer keeps `type` in
    /// its own column, never in the properties blob, so the column is what the
    /// default's parsed `type` reads), and each one's edges are counted from
    /// the adjacency lists. Out- and in-edges are counted apart so a self-loop
    /// counts twice, as in the default; an undirected `-[r]-` pattern would
    /// leave that to the engine. Only the degree-one rows are parsed, so a
    /// malformed payload elsewhere in the graph cannot fail the read.
    async fn get_degree_one_nodes(&self, node_type: &str) -> GraphDBResult<Vec<GraphNode>> {
        let query = format!(
            "MATCH (n:Node) WHERE n.type = '{}' \
             OPTIONAL MATCH (n)-[o:EDGE]->(:Node) \
             WITH n, count(o) AS out_degree \
             OPTIONAL MATCH (n)<-[i:EDGE]-(:Node) \
             WITH n, out_degree, count(i) AS in_degree \
             WHERE out_degree + in_degree = 1 \
             RETURN n.id AS id, n.name AS name, n.type AS type, n.properties AS properties",
            Self::escape_cypher_string(node_type)
        );
        let mut nodes = Vec::new();
        for row in self.execute_query(&query)? {
            if row.len() < Self::NODE_QUERY_COLUMN_COUNT {
                continue;
            }
            let Some(id) = row[0].as_str() else {
                continue;
            };
            let mut node_data = NodeData::new();
            node_data.insert(Cow::Borrowed("id"), json!(id));
            if let Some(name) = row[1].as_str() {
                node_data.insert(Cow::Borrowed("name"), json!(name));
            }
            if let Some(node_type) = row[2].as_str() {
                node_data.insert(Cow::Borrowed("type"), json!(node_type));
            }
            if let Some(props) = row[3].as_str() {
                node_data.insert(Cow::Borrowed("properties"), json!(props));
            }
            let parsed = self.parse_node_data(node_data)?;
            if let Some(parsed_id) = parsed.get("id").and_then(|v| v.as_str()) {
                nodes.push((parsed_id.to_string(), parsed));
            }
        }
        Ok(nodes)
    }

    async fn get_graph_metrics(
        &self,
        _include_optional: bool,
    ) -> GraphDBResult<HashMap<Cow<'static, str>, serde_json::Value>> {
        let mut metrics = HashMap::new();

        // Get node count
        let node_count_results = self.execute_query("MATCH (n:Node) RETURN COUNT(n) AS count")?;
        let node_count = node_count_results
            .first()
            .and_then(|row| row.first())
            .and_then(|v| v.as_i64())
            .unwrap_or(0);

        // Get edge count
        let edge_count_results =
            self.execute_query("MATCH ()-[r:EDGE]->() RETURN COUNT(r) AS count")?;
        let edge_count = edge_count_results
            .first()
            .and_then(|row| row.first())
            .and_then(|v| v.as_i64())
            .unwrap_or(0);

        metrics.insert(Cow::Borrowed("node_count"), json!(node_count));
        metrics.insert(Cow::Borrowed("edge_count"), json!(edge_count));

        Ok(metrics)
    }

    /// Read only the node half of the store and apply
    /// [`node_label_contains`](crate::node_label_contains) in Rust.
    ///
    /// Ladybug keeps a node's extra properties as a serialised JSON *string*
    /// column, so the four non-`type` label keys are not addressable from
    /// Cypher here the way they are from Postgres' jsonb. The win over the
    /// default is therefore narrower but still real: `MATCH (a:Node)-[r:EDGE]->(b:Node)`
    /// is never run, so the whole edge table stays unread. Because the filter
    /// runs on fully parsed rows it is the exact predicate, not a superset —
    /// callers re-applying it is harmless either way.
    async fn get_candidate_nodes_by_label(&self, needle: &str) -> GraphDBResult<Vec<GraphNode>> {
        let nodes_query = "MATCH (n:Node) RETURN n.id AS id, n.name AS name, n.type AS type, n.properties AS properties";
        let node_results = self.execute_query(nodes_query)?;

        let mut nodes = Vec::new();
        for row in node_results {
            if row.len() >= Self::NODE_QUERY_COLUMN_COUNT {
                let mut node_data = NodeData::new();
                if let Some(id_str) = row[0].as_str() {
                    node_data.insert(Cow::Borrowed("id"), json!(id_str));
                }
                if let Some(name_str) = row[1].as_str() {
                    node_data.insert(Cow::Borrowed("name"), json!(name_str));
                }
                if let Some(type_str) = row[2].as_str() {
                    node_data.insert(Cow::Borrowed("type"), json!(type_str));
                }
                if let Some(props_str) = row[3].as_str() {
                    node_data.insert(Cow::Borrowed("properties"), json!(props_str));
                }
                let parsed_node = self.parse_node_data(node_data)?;
                if !crate::node_label_contains(&parsed_node, needle) {
                    continue;
                }
                if let Some(id_str) = parsed_node.get("id").and_then(|v| v.as_str()) {
                    nodes.push((id_str.to_string(), parsed_node));
                }
            }
        }
        Ok(nodes)
    }

    async fn get_filtered_graph_data(
        &self,
        attribute_filters: &HashMap<Cow<'static, str>, Vec<serde_json::Value>>,
    ) -> GraphDBResult<(Vec<GraphNode>, Vec<EdgeData>)> {
        // If no filters, return entire graph
        if attribute_filters.is_empty() {
            return self.get_graph_data().await;
        }

        // The WHERE clause on the core fields (id, name, type), for the node
        // variable `var`. Property fields are filtered in Rust after loading.
        let where_for = |var: &str| -> Vec<String> {
            let mut where_clauses = Vec::new();
            for (attr, values) in attribute_filters {
                if values.is_empty() || !matches!(attr.as_ref(), "id" | "name" | "type") {
                    continue;
                }
                let value_clauses: Vec<String> = values
                    .iter()
                    .map(|v| {
                        if let Some(s) = v.as_str() {
                            format!(
                                "{var}.{} = '{}'",
                                attr,
                                s.replace('\\', "\\\\").replace('\'', "\\'")
                            )
                        } else {
                            format!("{var}.{attr} = {v}")
                        }
                    })
                    .collect();
                if value_clauses.len() == 1 {
                    where_clauses.push(value_clauses[0].clone());
                } else {
                    where_clauses.push(format!("({})", value_clauses.join(" OR ")));
                }
            }
            where_clauses
        };
        let node_clauses = where_for("n");

        // Build final query with optional WHERE clause
        let where_clause = if node_clauses.is_empty() {
            String::new()
        } else {
            format!("WHERE {}", node_clauses.join(" AND "))
        };

        // Get filtered nodes
        let nodes_query = format!(
            "MATCH (n:Node) {where_clause} RETURN n.id AS id, n.name AS name, n.type AS type, n.properties AS properties"
        );

        let node_results = self.execute_query(&nodes_query)?;

        // Parse nodes and collect IDs
        let mut nodes = Vec::new();
        let mut node_ids: HashSet<String> = HashSet::new();

        for row in node_results {
            if row.len() >= Self::NODE_QUERY_COLUMN_COUNT {
                let mut node_data = NodeData::new();
                if let Some(id_str) = row[0].as_str() {
                    node_data.insert(Cow::Borrowed("id"), json!(id_str));
                }
                if let Some(name_str) = row[1].as_str() {
                    node_data.insert(Cow::Borrowed("name"), json!(name_str));
                }
                if let Some(type_str) = row[2].as_str() {
                    node_data.insert(Cow::Borrowed("type"), json!(type_str));
                }
                if let Some(props_str) = row[3].as_str() {
                    node_data.insert(Cow::Borrowed("properties"), json!(props_str));
                }

                let parsed_node = self.parse_node_data(node_data)?;

                // Apply property filters in Rust if needed
                if self.matches_property_filters(&parsed_node, attribute_filters)
                    && let Some(id_str) = parsed_node.get("id").and_then(|v| v.as_str())
                {
                    node_ids.insert(id_str.to_string());
                    nodes.push((id_str.to_string(), parsed_node));
                }
            }
        }

        // Get edges connecting filtered nodes
        if node_ids.is_empty() {
            return Ok((nodes, Vec::new()));
        }

        // The edges between nodes the same core-field clause matches, kept
        // when both ends are filtered nodes. The clause is repeated on both
        // ends rather than inlining every matched id: an id list grows the
        // query (twice) with the graph and makes each membership test a
        // list scan (SDK-1702 review).
        let edge_clauses: Vec<String> = where_for("a").into_iter().chain(where_for("b")).collect();
        let edge_where = if edge_clauses.is_empty() {
            String::new()
        } else {
            format!("WHERE {}", edge_clauses.join(" AND "))
        };
        let edges_query = format!(
            "MATCH (a:Node)-[r:EDGE]->(b:Node) {edge_where} RETURN a.id, b.id, r.relationship_name, r.properties"
        );

        let edge_results = self.execute_query(&edges_query)?;
        let mut edges = Vec::new();

        for row in edge_results {
            if row.len() >= Self::EDGE_QUERY_COLUMN_COUNT {
                let source_id = row[0].as_str().unwrap_or("").to_string();
                let target_id = row[1].as_str().unwrap_or("").to_string();
                let rel_name = row[2].as_str().unwrap_or("").to_string();
                let props = if let Some(props_str) = row[3].as_str() {
                    let clean = sanitize_json_control_chars(props_str);
                    serde_json::from_str(&clean).unwrap_or_default()
                } else {
                    HashMap::new()
                };
                if !node_ids.contains(&source_id) || !node_ids.contains(&target_id) {
                    continue;
                }
                edges.push((source_id, target_id, rel_name, props));
            }
        }

        Ok((nodes, edges))
    }

    async fn get_nodeset_subgraph(
        &self,
        node_type: &str,
        node_names: &[String],
        node_name_filter_operator: &str,
    ) -> GraphDBResult<(Vec<GraphNode>, Vec<EdgeData>)> {
        // Early return for empty node_names
        if node_names.is_empty() {
            return Ok((Vec::new(), Vec::new()));
        }

        // Build IN clause for names
        let name_list = node_names
            .iter()
            .map(|name| format!("'{}'", name.replace('\\', "\\\\").replace('\'', "\\'")))
            .collect::<Vec<_>>()
            .join(", ");

        // Query for specific (primary) nodes matching type and names
        let nodes_query = format!(
            "MATCH (n:Node) WHERE n.type = '{}' AND n.name IN [{}] RETURN n.id AS id, n.name AS name, n.type AS type, n.properties AS properties",
            node_type.replace('\\', "\\\\").replace('\'', "\\'"),
            name_list
        );

        let node_results = self.execute_query(&nodes_query)?;

        let mut primary_node_ids: Vec<String> = Vec::new();

        // Parse primary node IDs
        for row in &node_results {
            if row.len() >= Self::NODE_QUERY_COLUMN_COUNT
                && let Some(id_str) = row[0].as_str()
            {
                primary_node_ids.push(id_str.to_string());
            }
        }

        if primary_node_ids.is_empty() {
            return Ok((Vec::new(), Vec::new()));
        }

        // Gather 1-hop neighbor IDs per primary node, applying OR/AND logic.
        let use_and = node_name_filter_operator.eq_ignore_ascii_case("AND");
        let mut neighbor_id_set: Option<HashSet<String>> = None;

        for primary_id in &primary_node_ids {
            let escaped_id = primary_id.replace('\\', "\\\\").replace('\'', "\\'");
            let neighbor_query = format!(
                "MATCH (n:Node)-[:EDGE]-(nbr:Node) WHERE n.id = '{escaped_id}' RETURN DISTINCT nbr.id"
            );
            let nbr_results = self.execute_query(&neighbor_query)?;
            let nbr_ids: HashSet<String> = nbr_results
                .iter()
                .filter_map(|row| row.first().and_then(|v| v.as_str()).map(str::to_string))
                .collect();

            match neighbor_id_set {
                None => {
                    neighbor_id_set = Some(nbr_ids);
                }
                Some(ref mut existing) => {
                    if use_and {
                        // AND: keep only IDs present in all sets (intersection)
                        existing.retain(|id| nbr_ids.contains(id));
                    } else {
                        // OR: add all neighbor IDs (union)
                        existing.extend(nbr_ids);
                    }
                }
            }
        }

        // Union of primary nodes and their filtered neighbors
        let mut all_ids: HashSet<String> = primary_node_ids.iter().cloned().collect();
        if let Some(nbr_set) = neighbor_id_set {
            all_ids.extend(nbr_set);
        }

        let id_list = all_ids
            .iter()
            .map(|id| format!("'{}'", id.replace('\\', "\\\\").replace('\'', "\\'")))
            .collect::<Vec<_>>()
            .join(", ");

        // Fetch full node data for all IDs
        let all_nodes_query = format!(
            "MATCH (n:Node) WHERE n.id IN [{id_list}] RETURN n.id AS id, n.name AS name, n.type AS type, n.properties AS properties"
        );
        let all_node_results = self.execute_query(&all_nodes_query)?;

        let mut nodes: Vec<GraphNode> = Vec::new();
        for row in all_node_results {
            if row.len() >= Self::NODE_QUERY_COLUMN_COUNT {
                let mut node_data = NodeData::new();
                if let Some(id_str) = row[0].as_str() {
                    node_data.insert(Cow::Borrowed("id"), json!(id_str));
                }
                if let Some(name_str) = row[1].as_str() {
                    node_data.insert(Cow::Borrowed("name"), json!(name_str));
                }
                if let Some(type_str) = row[2].as_str() {
                    node_data.insert(Cow::Borrowed("type"), json!(type_str));
                }
                if let Some(props_str) = row[3].as_str() {
                    node_data.insert(Cow::Borrowed("properties"), json!(props_str));
                }

                let parsed_node = self.parse_node_data(node_data)?;
                if let Some(id_str) = parsed_node.get("id").and_then(|v| v.as_str()) {
                    nodes.push((id_str.to_string(), parsed_node));
                }
            }
        }

        // Get all edges between nodes in the final set
        let edges_query = format!(
            "MATCH (a:Node)-[r:EDGE]->(b:Node) WHERE a.id IN [{id_list}] AND b.id IN [{id_list}] RETURN a.id, b.id, r.relationship_name, r.properties"
        );

        let edge_results = self.execute_query(&edges_query)?;
        let mut edges = Vec::new();

        for row in edge_results {
            if row.len() >= Self::EDGE_QUERY_COLUMN_COUNT {
                let source_id = row[0].as_str().unwrap_or("").to_string();
                let target_id = row[1].as_str().unwrap_or("").to_string();
                let rel_name = row[2].as_str().unwrap_or("").to_string();
                let props = if let Some(props_str) = row[3].as_str() {
                    let clean = sanitize_json_control_chars(props_str);
                    serde_json::from_str(&clean).unwrap_or_default()
                } else {
                    HashMap::new()
                };
                edges.push((source_id, target_id, rel_name, props));
            }
        }

        Ok((nodes, edges))
    }

    async fn get_neighborhood(
        &self,
        node_ids: &[String],
        depth: usize,
    ) -> GraphDBResult<(Vec<GraphNode>, Vec<EdgeData>)> {
        if node_ids.is_empty() {
            return Ok((Vec::new(), Vec::new()));
        }

        // Escaped, quoted, bracketed seed-id list for the traversal query.
        let seed_list = node_ids
            .iter()
            .map(|id| format!("'{}'", id.replace('\\', "\\\\").replace('\'', "\\'")))
            .collect::<Vec<_>>()
            .join(", ");

        // Resolve the full node-id set: seeds plus every node reachable within
        // `depth` undirected hops. Undirected traversal is correct here —
        // direction only matters for the edges we ultimately return, not for
        // which node ids count as within range.
        let mut all_ids: HashSet<String> = node_ids.iter().cloned().collect();

        if depth > 0 {
            let neighbor_query = format!(
                "MATCH (seed:Node)-[r:EDGE*1..{depth}]-(neighbor:Node) WHERE seed.id IN [{seed_list}] RETURN DISTINCT neighbor.id"
            );
            let neighbor_results = self.execute_query(&neighbor_query)?;
            for row in &neighbor_results {
                if let Some(id) = row.first().and_then(|v| v.as_str()) {
                    all_ids.insert(id.to_string());
                }
            }
        }

        let id_list = all_ids
            .iter()
            .map(|id| format!("'{}'", id.replace('\\', "\\\\").replace('\'', "\\'")))
            .collect::<Vec<_>>()
            .join(", ");

        // Fetch full node rows for every id in the resolved set.
        let nodes_query = format!(
            "MATCH (n:Node) WHERE n.id IN [{id_list}] RETURN n.id AS id, n.name AS name, n.type AS type, n.properties AS properties"
        );
        let node_results = self.execute_query(&nodes_query)?;

        let mut nodes: Vec<GraphNode> = Vec::new();
        for row in node_results {
            if row.len() >= Self::NODE_QUERY_COLUMN_COUNT {
                let mut node_data = NodeData::new();
                if let Some(id_str) = row[0].as_str() {
                    node_data.insert(Cow::Borrowed("id"), json!(id_str));
                }
                if let Some(name_str) = row[1].as_str() {
                    node_data.insert(Cow::Borrowed("name"), json!(name_str));
                }
                if let Some(type_str) = row[2].as_str() {
                    node_data.insert(Cow::Borrowed("type"), json!(type_str));
                }
                if let Some(props_str) = row[3].as_str() {
                    node_data.insert(Cow::Borrowed("properties"), json!(props_str));
                }
                let parsed_node = self.parse_node_data(node_data)?;
                if let Some(id_str) = parsed_node.get("id").and_then(|v| v.as_str()) {
                    nodes.push((id_str.to_string(), parsed_node));
                }
            }
        }

        // Fetch edges with the DIRECTED pattern so the true stored direction is
        // preserved. This is the bug fix vs. the undirected
        // get_connections/get_edges, which always report the queried node as the
        // source: `a.id`/`b.id` come straight from the directed match here.
        let edges_query = format!(
            "MATCH (a:Node)-[r:EDGE]->(b:Node) WHERE a.id IN [{id_list}] AND b.id IN [{id_list}] RETURN a.id, b.id, r.relationship_name, r.properties"
        );
        let edge_results = self.execute_query(&edges_query)?;

        let mut edges = Vec::new();
        for row in edge_results {
            if row.len() >= Self::EDGE_QUERY_COLUMN_COUNT {
                let source_id = row[0].as_str().unwrap_or("").to_string();
                let target_id = row[1].as_str().unwrap_or("").to_string();
                let rel_name = row[2].as_str().unwrap_or("").to_string();
                let props = if let Some(props_str) = row[3].as_str() {
                    let clean = sanitize_json_control_chars(props_str);
                    serde_json::from_str(&clean).unwrap_or_default()
                } else {
                    HashMap::new()
                };
                edges.push((source_id, target_id, rel_name, props));
            }
        }

        Ok((nodes, edges))
    }

    /// The `Timestamp` nodes alone (`n.type` is a column), with the window
    /// test applied to their parsed properties.
    ///
    /// Python's Ladybug adapter runs the window test in Cypher through
    /// `json_extract` on the properties string. That needs Ladybug's JSON
    /// extension, which this adapter deliberately never installs (see
    /// [`GraphDBTrait::initialize`]), so the query here narrows to the
    /// `Timestamp` rows and the comparison runs on the parsed JSON instead —
    /// the same rows, without the edge table the default scan reads.
    ///
    /// The span records how many `Timestamp` rows were scanned
    /// (`cognee.db.row_count`) against how many fell in the window
    /// (`cognee.db.matched_count`), so the cost of the full scan is visible
    /// as the graph grows.
    #[instrument(
        name = "cognee.db.graph.timestamps_in_range",
        level = "info",
        skip_all,
        fields(
            cognee.db.system = "ladybug",
            cognee.db.row_count = tracing::field::Empty,
            cognee.db.matched_count = tracing::field::Empty,
        ),
        err,
    )]
    async fn get_timestamps_in_range(
        &self,
        start_ms: Option<i64>,
        end_ms: Option<i64>,
    ) -> GraphDBResult<Vec<crate::WindowTimestamp>> {
        // A full scan of the `Timestamp` nodes, each one's properties string
        // JSON-parsed on every call: without the JSON extension the window
        // cannot be pushed into the query, so every timestamp is read and
        // tested here (see the doc comment above).
        let query = format!(
            "MATCH (n:Node) WHERE n.type = '{}' RETURN n.id, n.properties",
            Self::escape_cypher_string(cognee_models::Timestamp::TYPE_NAME)
        );
        let rows = self.execute_query(&query)?;
        Span::current().record(COGNEE_DB_ROW_COUNT, rows.len() as i64);
        let mut matches = Vec::new();
        for row in rows {
            let Some(timestamp) = Self::window_timestamp_from_columns(row.first(), row.get(1))?
            else {
                continue;
            };
            if timestamp.overlaps(start_ms, end_ms) {
                matches.push(timestamp);
            }
        }
        Span::current().record("cognee.db.matched_count", matches.len() as i64);
        crate::temporal::sort_window(&mut matches);
        Ok(matches)
    }

    /// Python's two Cypher patterns — a candidate's edge straight into a
    /// `Timestamp`, and a candidate chunk's `contains` edge to an `Entity`
    /// with an edge into one — with the window test run on the parsed
    /// properties of the timestamps they reach (see
    /// [`get_timestamps_in_range`](Self::get_timestamps_in_range) for why it
    /// is not in the query).
    async fn get_temporal_anchors(
        &self,
        chunk_ids: &[String],
        entity_ids: &[String],
        start_ms: Option<i64>,
        end_ms: Option<i64>,
    ) -> GraphDBResult<crate::TemporalAnchors> {
        let chunk_set: HashSet<String> = chunk_ids.iter().cloned().collect();
        let entity_set: HashSet<String> = entity_ids.iter().cloned().collect();
        if chunk_set.is_empty() && entity_set.is_empty() {
            return Ok(crate::TemporalAnchors::default());
        }
        let timestamp_type = Self::escape_cypher_string(cognee_models::Timestamp::TYPE_NAME);
        // Parsed once per timestamp id: one node is typically reached by many
        // candidates.
        let mut in_window: HashMap<String, bool> = HashMap::new();
        let mut check = |id_value: Option<&serde_json::Value>,
                         props_value: Option<&serde_json::Value>|
         -> GraphDBResult<Option<String>> {
            let Some(id) = id_value.and_then(|v| v.as_str()) else {
                return Ok(None);
            };
            if let Some(hit) = in_window.get(id) {
                return Ok(hit.then(|| id.to_string()));
            }
            let hit = Self::window_timestamp_from_columns(id_value, props_value)?
                .is_some_and(|timestamp| timestamp.overlaps(start_ms, end_ms));
            in_window.insert(id.to_string(), hit);
            Ok(hit.then(|| id.to_string()))
        };

        let candidate_list = Self::cypher_id_list(
            chunk_set
                .iter()
                .chain(entity_set.iter())
                .map(String::as_str),
        );
        let direct_query = format!(
            "MATCH (c:Node)-[r:EDGE]->(t:Node) WHERE c.id IN [{candidate_list}] \
             AND t.type = '{timestamp_type}' RETURN DISTINCT c.id, t.id, t.properties"
        );
        let mut direct_rows = Vec::new();
        for row in self.execute_query(&direct_query)? {
            let (Some(candidate), Some(timestamp)) = (
                row.first().and_then(|v| v.as_str()).map(str::to_string),
                check(row.get(1), row.get(2))?,
            ) else {
                continue;
            };
            direct_rows.push((candidate, timestamp));
        }

        let mut via_rows = Vec::new();
        if !chunk_set.is_empty() {
            let chunk_list = Self::cypher_id_list(chunk_set.iter().map(String::as_str));
            let via_query = format!(
                "MATCH (c:Node)-[r1:EDGE]->(e:Node)-[r2:EDGE]->(t:Node) \
                 WHERE c.id IN [{chunk_list}] AND r1.relationship_name = '{}' \
                 AND e.type = '{}' AND t.type = '{timestamp_type}' \
                 RETURN DISTINCT c.id, e.id, t.id, t.properties",
                Self::escape_cypher_string(crate::temporal::CONTAINS_RELATIONSHIP),
                Self::escape_cypher_string(crate::temporal::ENTITY_NODE_TYPE),
            );
            for row in self.execute_query(&via_query)? {
                let (Some(chunk), Some(entity), Some(timestamp)) = (
                    row.first().and_then(|v| v.as_str()).map(str::to_string),
                    row.get(1).and_then(|v| v.as_str()).map(str::to_string),
                    check(row.get(2), row.get(3))?,
                ) else {
                    continue;
                };
                via_rows.push((chunk, entity, timestamp));
            }
        }
        Ok(crate::TemporalAnchors::from_rows(
            direct_rows,
            via_rows,
            &chunk_set,
        ))
    }

    /// Python's `cypher_degree_seeds`: rank the endpoints of one bounded
    /// sample of stored edges in the store, then fill with ids only when the
    /// sample has fewer than `top_k` distinct endpoints. Ties and the fill
    /// are ordered by id so the result equals the default on any graph the
    /// sample covers whole.
    async fn get_top_degree_node_ids(&self, top_k: usize) -> GraphDBResult<Vec<String>> {
        crate::validate_top_k(top_k)?;
        let sample = crate::DEGREE_SEED_EDGE_SAMPLE_ROWS;
        let ranked = self.execute_query(&format!(
            "MATCH (a:Node)-[r:EDGE]->(b:Node) \
             WITH a.id AS source_id, b.id AS target_id LIMIT {sample} \
             UNWIND [source_id, target_id] AS id \
             WITH id WHERE id IS NOT NULL \
             RETURN id, count(*) AS degree ORDER BY degree DESC, id LIMIT {top_k}"
        ))?;
        let mut seeds: Vec<String> = ranked
            .iter()
            .filter_map(|row| row.first().and_then(|v| v.as_str()).map(str::to_string))
            .collect();
        if seeds.len() < top_k {
            let exclude = if seeds.is_empty() {
                String::new()
            } else {
                format!(
                    " AND NOT n.id IN [{}]",
                    Self::cypher_id_list(seeds.iter().map(String::as_str))
                )
            };
            let remaining = top_k - seeds.len();
            let fill = self.execute_query(&format!(
                "MATCH (n:Node) WHERE n.id IS NOT NULL{exclude} \
                 RETURN n.id ORDER BY n.id LIMIT {remaining}"
            ))?;
            seeds.extend(
                fill.iter()
                    .filter_map(|row| row.first().and_then(|v| v.as_str()).map(str::to_string)),
            );
        }
        Ok(seeds)
    }

    /// The shared membership walk with each hop read as id pairs only, then
    /// node rows for the members alone and the edges among them. Unlike the
    /// default, nothing outside the admitted members is ever hydrated.
    async fn get_bounded_neighborhood(
        &self,
        node_ids: &[String],
        depth: usize,
        max_nodes: usize,
        property_keys: Option<&[String]>,
    ) -> GraphDBResult<crate::BoundedNeighborhood> {
        const BATCH: usize = 500;
        crate::validate_bounded_neighborhood_args(depth, max_nodes)?;
        let seeds = crate::unique_node_ids(node_ids);
        if seeds.is_empty() {
            return Ok(crate::BoundedNeighborhood::default());
        }

        let mut existing: HashSet<String> = HashSet::new();
        for chunk in seeds.chunks(BATCH) {
            let rows = self.execute_query(&format!(
                "MATCH (n:Node) WHERE n.id IN [{}] RETURN n.id",
                Self::cypher_id_list(chunk.iter().map(String::as_str))
            ))?;
            existing.extend(
                rows.iter()
                    .filter_map(|row| row.first().and_then(|v| v.as_str()).map(str::to_string)),
            );
        }
        let existing_seeds: Vec<String> = seeds
            .into_iter()
            .filter(|id| existing.contains(id))
            .collect();

        let mut bfs = crate::bounded::BoundedBfs::new(existing_seeds, max_nodes);
        for _ in 0..depth {
            if bfs.is_done() {
                break;
            }
            let mut neighbors: HashMap<String, Vec<String>> = HashMap::new();
            for chunk in bfs.frontier().chunks(BATCH) {
                let rows = self.execute_query(&format!(
                    "MATCH (a:Node)-[r:EDGE]-(b:Node) WHERE a.id IN [{}] RETURN DISTINCT a.id, b.id",
                    Self::cypher_id_list(chunk.iter().map(String::as_str))
                ))?;
                for row in rows {
                    if let (Some(a), Some(b)) = (
                        row.first().and_then(|v| v.as_str()),
                        row.get(1).and_then(|v| v.as_str()),
                    ) {
                        neighbors
                            .entry(a.to_string())
                            .or_default()
                            .push(b.to_string());
                    }
                }
            }
            bfs.advance(&neighbors);
        }
        let members = bfs.into_members();
        if members.is_empty() {
            return Ok(crate::BoundedNeighborhood::default());
        }

        let member_ids: Vec<String> = members.iter().map(|(id, _)| id.clone()).collect();
        let rows = self.get_nodes(&member_ids).await?;
        let id_list = Self::cypher_id_list(member_ids.iter().map(String::as_str));
        // The directed pattern keeps the stored direction (see
        // `get_neighborhood`, which induces its edges the same way).
        let query = format!(
            "MATCH (a:Node)-[r:EDGE]->(b:Node) WHERE a.id IN [{id_list}] AND b.id IN [{id_list}] \
             RETURN a.id, b.id, r.relationship_name, r.properties"
        );
        let mut edges = Vec::new();
        for row in self.execute_query(&query)? {
            if row.len() >= Self::EDGE_QUERY_COLUMN_COUNT {
                let source_id = row[0].as_str().unwrap_or("").to_string();
                let target_id = row[1].as_str().unwrap_or("").to_string();
                let rel_name = row[2].as_str().unwrap_or("").to_string();
                let props = if let Some(props_str) = row[3].as_str() {
                    let clean = sanitize_json_control_chars(props_str);
                    serde_json::from_str(&clean).unwrap_or_default()
                } else {
                    HashMap::new()
                };
                edges.push((source_id, target_id, rel_name, props));
            }
        }
        Ok(crate::BoundedNeighborhood::assemble(
            &members,
            rows,
            edges,
            property_keys,
        ))
    }

    /// Python's one-hop `is_a` query, batched: the `is_a` edges and the
    /// target names only, instead of the default's whole one-hop
    /// neighbourhood.
    async fn get_entity_type_names(
        &self,
        entity_ids: &[String],
    ) -> GraphDBResult<HashMap<String, String>> {
        const BATCH: usize = 500;
        let entities = crate::unique_node_ids(entity_ids);
        let mut rows_out: Vec<(String, String)> = Vec::new();
        for chunk in entities.chunks(BATCH) {
            let query = format!(
                "MATCH (n:Node)-[r:EDGE]->(t:Node) WHERE n.id IN [{}] \
                 AND r.relationship_name = '{}' AND t.type = '{}' RETURN n.id, t.name",
                Self::cypher_id_list(chunk.iter().map(String::as_str)),
                Self::escape_cypher_string(crate::IS_A_RELATIONSHIP),
                Self::escape_cypher_string(crate::ENTITY_TYPE_NODE_TYPE),
            );
            for row in self.execute_query(&query)? {
                if let (Some(entity), Some(name)) = (
                    row.first().and_then(|v| v.as_str()),
                    row.get(1).and_then(|v| v.as_str()),
                ) {
                    rows_out.push((entity.to_string(), name.to_string()));
                }
            }
        }
        Ok(crate::bounded::fold_entity_type_rows(rows_out))
    }

    // -----------------------------------------------------------------
    // In-place property updates
    // -----------------------------------------------------------------
    //
    // Ladybug stores node/edge custom properties as a JSON string column
    // named `properties`. To update a single key without cascading
    // deletes, we read the current JSON, merge the new value, and rewrite
    // the column via a single MATCH ... SET ... statement.
    async fn update_node_property(
        &self,
        node_id: &str,
        key: &str,
        value: serde_json::Value,
    ) -> GraphDBResult<()> {
        // Read-modify-write of the whole `properties` blob, so the lock has to
        // span both halves: a concurrent `add_nodes_raw` (which holds it and
        // `SET n.properties = <full blob>`) would otherwise land between the
        // read and the write and lose this update entirely. Nothing in the body
        // awaits, so holding the guard across it is safe, and no locked path
        // calls back into here.
        let _write_guard = self.write_lock.lock().await;
        let read_query = format!(
            "MATCH (n:Node) WHERE n.id = '{}' RETURN n.properties AS properties",
            node_id.replace('\\', "\\\\").replace('\'', "\\'")
        );
        let rows = self.execute_query(&read_query)?;
        let mut props: serde_json::Map<String, serde_json::Value> = if let Some(row) = rows.first()
            && let Some(props_str) = row.first().and_then(|v| v.as_str())
        {
            let clean = sanitize_json_control_chars(props_str);
            serde_json::from_str(&clean).unwrap_or_default()
        } else {
            return Err(GraphDBError::NodeError(format!(
                "Node not found: {node_id}"
            )));
        };
        props.insert(key.to_string(), value);
        let mut props_val = serde_json::Value::Object(props);
        sanitize_json_value(&mut props_val);
        let props_json =
            serde_json::to_string(&props_val).map_err(GraphDBError::SerializationError)?;

        let now = Utc::now();
        let ts = now.format("%Y-%m-%d %H:%M:%S%.6f").to_string();
        let db = self.db()?;
        let conn = Connection::new(&db).map_err(|e| {
            GraphDBError::ConnectionError(format!("Failed to create connection: {e}"))
        })?;
        let set_query = format!(
            "MATCH (n:Node) WHERE n.id = '{}' SET n.properties = '{}', n.updated_at = timestamp('{}')",
            node_id.replace('\\', "\\\\").replace('\'', "\\'"),
            props_json.replace('\\', "\\\\").replace('\'', "\\'"),
            ts
        );
        conn.query(&set_query)
            .map_err(|e| GraphDBError::NodeError(format!("Failed to update node property: {e}")))?;
        Ok(())
    }

    async fn update_edge_property(
        &self,
        source_id: &str,
        target_id: &str,
        relationship_name: &str,
        key: &str,
        value: serde_json::Value,
    ) -> GraphDBResult<()> {
        // Same read-modify-write of a whole `properties` blob as
        // `update_node_property`, against `add_edges`' full-blob `ON MATCH SET`
        // — so the lock spans both halves here too.
        let _write_guard = self.write_lock.lock().await;
        let src_esc = source_id.replace('\\', "\\\\").replace('\'', "\\'");
        let tgt_esc = target_id.replace('\\', "\\\\").replace('\'', "\\'");
        let rel_esc = relationship_name.replace('\\', "\\\\").replace('\'', "\\'");

        let read_query = format!(
            "MATCH (a:Node)-[r:EDGE]->(b:Node) WHERE a.id = '{src_esc}' AND b.id = '{tgt_esc}' AND r.relationship_name = '{rel_esc}' RETURN r.properties AS properties"
        );
        let rows = self.execute_query(&read_query)?;
        let mut props: serde_json::Map<String, serde_json::Value> = if let Some(row) = rows.first()
            && let Some(props_str) = row.first().and_then(|v| v.as_str())
        {
            let clean = sanitize_json_control_chars(props_str);
            serde_json::from_str(&clean).unwrap_or_default()
        } else {
            return Err(GraphDBError::EdgeError(format!(
                "Edge not found: {source_id} -[{relationship_name}]-> {target_id}"
            )));
        };
        props.insert(key.to_string(), value);
        let mut props_val = serde_json::Value::Object(props);
        sanitize_json_value(&mut props_val);
        let props_json =
            serde_json::to_string(&props_val).map_err(GraphDBError::SerializationError)?;

        let now = Utc::now();
        let ts = now.format("%Y-%m-%d %H:%M:%S%.6f").to_string();
        let db = self.db()?;
        let conn = Connection::new(&db).map_err(|e| {
            GraphDBError::ConnectionError(format!("Failed to create connection: {e}"))
        })?;
        let set_query = format!(
            "MATCH (a:Node)-[r:EDGE]->(b:Node) WHERE a.id = '{src_esc}' AND b.id = '{tgt_esc}' AND r.relationship_name = '{rel_esc}' SET r.properties = '{}', r.updated_at = timestamp('{ts}')",
            props_json.replace('\\', "\\\\").replace('\'', "\\'")
        );
        conn.query(&set_query)
            .map_err(|e| GraphDBError::EdgeError(format!("Failed to update edge property: {e}")))?;
        Ok(())
    }

    // -----------------------------------------------------------------
    // Batch feedback-weight methods — read the JSON properties column in
    // bulk and write individual in-place updates. We keep the writes in
    // individual statements (one per element) rather than a single
    // UNWIND because each node/edge carries its own merged JSON blob.
    // -----------------------------------------------------------------
    async fn get_node_feedback_weights(
        &self,
        node_ids: &[String],
    ) -> GraphDBResult<HashMap<String, f64>> {
        if node_ids.is_empty() {
            return Ok(HashMap::new());
        }
        let id_list = node_ids
            .iter()
            .map(|id| format!("'{}'", id.replace('\\', "\\\\").replace('\'', "\\'")))
            .collect::<Vec<_>>()
            .join(", ");
        let query = format!(
            "MATCH (n:Node) WHERE n.id IN [{id_list}] RETURN n.id AS id, n.properties AS properties"
        );
        let rows = self.execute_query(&query)?;
        let mut out = HashMap::with_capacity(rows.len());
        for row in rows {
            if row.len() < 2 {
                continue;
            }
            let id = match row[0].as_str() {
                Some(s) => s.to_string(),
                None => continue,
            };
            if let Some(props_str) = row[1].as_str() {
                let clean = sanitize_json_control_chars(props_str);
                if let Ok(map) =
                    serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(&clean)
                    && let Some(v) = map.get("feedback_weight").and_then(|v| v.as_f64())
                {
                    out.insert(id, v);
                }
            }
        }
        Ok(out)
    }

    async fn set_node_feedback_weights(
        &self,
        updates: &HashMap<String, f64>,
    ) -> GraphDBResult<HashMap<String, bool>> {
        let mut out = HashMap::with_capacity(updates.len());
        for (id, w) in updates {
            let ok = self
                .update_node_property(id, "feedback_weight", serde_json::json!(w))
                .await
                .is_ok();
            out.insert(id.clone(), ok);
        }
        Ok(out)
    }

    /// Native batch truth-state read/write (`get_node_truth_state` /
    /// `set_node_truth_state` below), as Python's Ladybug adapter.
    async fn supports_truth_state(&self) -> GraphDBResult<bool> {
        Ok(true)
    }

    /// Native feedback-weight writes (`set_node_feedback_weights` /
    /// `set_edge_feedback_weights`), as Python's Ladybug adapter.
    async fn supports_feedback_weights(&self) -> GraphDBResult<bool> {
        Ok(true)
    }

    async fn get_node_truth_state(
        &self,
        node_ids: &[String],
    ) -> GraphDBResult<HashMap<String, crate::NodeTruthState>> {
        if node_ids.is_empty() {
            return Ok(HashMap::new());
        }
        let id_list = node_ids
            .iter()
            .map(|id| format!("'{}'", id.replace('\\', "\\\\").replace('\'', "\\'")))
            .collect::<Vec<_>>()
            .join(", ");
        let query = format!(
            "MATCH (n:Node) WHERE n.id IN [{id_list}] RETURN n.id AS id, n.properties AS properties"
        );
        let rows = self.execute_query(&query)?;
        let mut out = HashMap::with_capacity(rows.len());
        for row in rows {
            if row.len() < 2 {
                continue;
            }
            let id = match row[0].as_str() {
                Some(s) => s.to_string(),
                None => continue,
            };
            // Every returned row is an existing node; include it with defaulted
            // fields even when the truth-state properties are absent.
            let (truth_alignment, truth_epoch) = if let Some(props_str) = row[1].as_str() {
                let clean = sanitize_json_control_chars(props_str);
                match serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(&clean) {
                    Ok(map) => (
                        crate::traits::extract_truth_alignment(map.get("truth_alignment")),
                        crate::traits::extract_truth_epoch(map.get("truth_epoch")),
                    ),
                    Err(_) => (Vec::new(), -1),
                }
            } else {
                (Vec::new(), -1)
            };
            out.insert(
                id,
                crate::NodeTruthState {
                    truth_alignment,
                    truth_epoch,
                },
            );
        }
        Ok(out)
    }

    async fn set_node_truth_state(
        &self,
        updates: &HashMap<String, crate::NodeTruthState>,
    ) -> GraphDBResult<HashMap<String, bool>> {
        // Ladybug's `update_node_property` is an in-place JSON-merge SET, so two
        // calls per id is cheap. A single `UNWIND` batched write is an optional
        // follow-up (see P2-04 Risks), not required here.
        let mut out = HashMap::with_capacity(updates.len());
        for (id, state) in updates {
            let align_ok = self
                .update_node_property(id, "truth_alignment", json!(state.truth_alignment))
                .await
                .is_ok();
            let epoch_ok = self
                .update_node_property(id, "truth_epoch", json!(state.truth_epoch))
                .await
                .is_ok();
            out.insert(id.clone(), align_ok && epoch_ok);
        }
        Ok(out)
    }

    /// Two reads, as [`crate::edge_feedback`] describes: the edges whose
    /// properties contain a wanted id, then — only while an id is unmatched —
    /// the edges without a stored `edge_object_id`, whose ids are generated
    /// here.
    ///
    /// Python's adapter filters on `json_extract(r.properties,
    /// '$.edge_object_id')`, which needs Ladybug's JSON extension; this
    /// adapter never loads it (see [`GraphDBTrait::initialize`]), so the first
    /// read narrows with a `CONTAINS` on the properties string and the match
    /// is made on the parsed JSON. An id carrying a character JSON escapes
    /// (a quote, a backslash, a control or non-ASCII character) cannot be
    /// matched as text, so its batch reads every edge that stores an id
    /// instead. The second read keeps the edges whose properties do not
    /// mention `edge_object_id` at all.
    async fn find_edges_by_object_id(
        &self,
        edge_object_ids: &[String],
    ) -> GraphDBResult<HashMap<String, crate::EdgeObjectMatch>> {
        /// Ids per `CONTAINS` read, to bound the statement's length.
        const IDS_PER_READ: usize = 200;
        let mut matcher = crate::EdgeObjectIdMatcher::new(edge_object_ids);
        if matcher.is_empty() {
            return Ok(HashMap::new());
        }
        let offer_rows = |matcher: &mut crate::EdgeObjectIdMatcher,
                          rows: Vec<Vec<serde_json::Value>>,
                          stored: bool| {
            for row in rows {
                let (Some(source), Some(target), Some(relationship)) = (
                    row.first().and_then(|v| v.as_str()),
                    row.get(1).and_then(|v| v.as_str()),
                    row.get(2).and_then(|v| v.as_str()),
                ) else {
                    continue;
                };
                let properties = row
                    .get(3)
                    .and_then(|v| v.as_str())
                    .and_then(|raw| {
                        serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(
                            &sanitize_json_control_chars(raw),
                        )
                        .ok()
                    })
                    .unwrap_or_default();
                let stored_id = crate::edge_feedback::stored_edge_object_id(&properties);
                if stored != stored_id.is_some() {
                    continue;
                }
                matcher.offer(
                    source,
                    target,
                    relationship,
                    stored_id,
                    properties.get(crate::edge_properties::FEEDBACK_WEIGHT_KEY),
                );
            }
        };
        const RETURN: &str = "RETURN a.id AS source, b.id AS target, \
             r.relationship_name AS relationship, r.properties AS properties";

        for batch in matcher.wanted().chunks(IDS_PER_READ) {
            let plain = batch.iter().all(|id| {
                id.chars()
                    .all(|c| c.is_ascii() && !c.is_ascii_control() && c != '"' && c != '\\')
            });
            let filter = if plain {
                batch
                    .iter()
                    .map(|id| format!("r.properties CONTAINS '{}'", Self::escape_cypher_string(id)))
                    .collect::<Vec<_>>()
                    .join(" OR ")
            } else {
                "r.properties CONTAINS 'edge_object_id'".to_string()
            };
            let rows = self.execute_query(&format!(
                "MATCH (a:Node)-[r:EDGE]->(b:Node) WHERE {filter} {RETURN}"
            ))?;
            offer_rows(&mut matcher, rows, true);
        }
        if !matcher.unmatched().is_empty() {
            let rows = self.execute_query(&format!(
                "MATCH (a:Node)-[r:EDGE]->(b:Node) \
                 WHERE NOT r.properties CONTAINS 'edge_object_id' {RETURN}"
            ))?;
            offer_rows(&mut matcher, rows, false);
        }
        Ok(matcher.finish())
    }

    /// One keyed read per [`Self::EDGE_KEYS_PER_READ`] keys, the read the
    /// node and edge writes use to keep the learned properties.
    async fn get_edge_feedback_weights_by_key(
        &self,
        keys: &[crate::traits::EdgeKey],
    ) -> GraphDBResult<HashMap<crate::traits::EdgeKey, f64>> {
        let keys: Vec<(&str, &str, &str)> = keys
            .iter()
            .collect::<HashSet<_>>()
            .into_iter()
            .map(|(s, t, r)| (s.as_str(), t.as_str(), r.as_str()))
            .collect();
        Ok(self
            .stored_edge_properties(&keys)?
            .into_iter()
            .map(|(key, properties)| {
                let weight = crate::feedback_weight_or_default(
                    properties.get(crate::edge_properties::FEEDBACK_WEIGHT_KEY),
                );
                (key, weight)
            })
            .collect())
    }

    async fn set_edge_feedback_weights_by_key(
        &self,
        updates: &HashMap<crate::traits::EdgeKey, f64>,
    ) -> GraphDBResult<HashMap<crate::traits::EdgeKey, bool>> {
        let mut out = HashMap::with_capacity(updates.len());
        for (key, w) in updates {
            let ok = self
                .update_edge_property(
                    &key.0,
                    &key.1,
                    &key.2,
                    "feedback_weight",
                    serde_json::json!(w),
                )
                .await
                .is_ok();
            out.insert(key.clone(), ok);
        }
        Ok(out)
    }
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code — panics are acceptable failures"
)]
mod tests {
    use super::*;
    use crate::GraphDBTraitExt;
    use serde::Serialize;
    use serial_test::serial;
    use tempfile::TempDir;
    use tokio::task::JoinSet;

    /// The message `open_error` builds for a store whose header carries
    /// `version` (no header when `None`) and `format` at byte 44, given the
    /// engine's `engine_error`.
    fn open_error_with(version: Option<u64>, format: u8, engine_error: &str) -> String {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("graph");
        if let Some(version) = version {
            let mut header = b"LBUG".to_vec();
            header.extend_from_slice(&version.to_le_bytes());
            header.resize(4096, 0);
            header[HEADER_FORMAT_OFFSET] = format;
            std::fs::write(&path, header).unwrap();
        }
        match open_error(path.to_str().unwrap(), engine_error) {
            GraphDBError::InitializationError(message) => message,
            other => panic!("expected InitializationError, got {other:?}"),
        }
    }

    /// [`open_error_with`] for a header without the 0.15+ format byte.
    fn open_error_for(version: Option<u64>, engine_error: &str) -> String {
        open_error_with(version, 0, engine_error)
    }

    /// A WAL header (database id, checksum `flag`, and a zero checksum when
    /// the flag is set) followed by `body`.
    fn wal_bytes(flag: u8, body: &[u8]) -> Vec<u8> {
        let mut bytes = vec![0xab; WAL_CHECKSUM_FLAG_OFFSET];
        bytes.push(flag);
        if flag == 1 {
            bytes.extend_from_slice(&[0; WAL_CHECKSUM_LEN]);
        }
        bytes.extend_from_slice(body);
        bytes
    }

    /// [`wal_has_record_lengths`] on a whole file's bytes.
    fn classify(bytes: &[u8]) -> WalRecords {
        let prefix = &bytes[..bytes.len().min(WAL_PREFIX_LEN)];
        wal_has_record_lengths(prefix, bytes.len() as u64)
    }

    /// A record in the lbug 0.18+ format: its length, its type and `payload`
    /// zero bytes, then the entry's checksum when `flag` is set.
    fn record_with_length(flag: u8, record_type: u8, payload: usize) -> Vec<u8> {
        let mut record = ((1 + payload) as u64).to_le_bytes().to_vec();
        record.push(record_type);
        record.extend(std::iter::repeat_n(0, payload));
        if flag == 1 {
            record.extend_from_slice(&[0; WAL_CHECKSUM_LEN]);
        }
        record
    }

    #[test]
    fn wal_records_tell_the_lbug_0_18_format_from_older_ones() {
        // The WALs lbug 0.14.1 and ladybug 0.15.3 left (checksummed, each
        // record led by its type): the engine drops them.
        let fixtures =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/ladybug");
        for name in [
            "lbug-0.14.1-pending-wal.lbug.wal",
            "lbug-0.15.3-pending-wal.lbug.wal",
        ] {
            let bytes = std::fs::read(fixtures.join(name)).unwrap();
            assert_eq!(classify(&bytes), WalRecords::Other, "{name}");
        }
        // The linked engine's own WAL from an interrupted upgrade checkpoint
        // (a lone CHECKPOINT record), and ladybug 0.23.0's after five commits.
        for name in [
            "lbug-0.14.1-clean.lbug.upgrade-killed.wal",
            "lbug-0.15.3-clean.lbug.upgrade-killed.wal",
            "lbug-0.15.3-clean.lbug.lbug-0.23.0.wal",
        ] {
            let bytes = std::fs::read(fixtures.join(name)).unwrap();
            assert_eq!(classify(&bytes), WalRecords::WithLengths, "{name}");
        }

        // With checksums (what every engine cognee runs writes).
        for record_type in WAL_FIRST_RECORD_TYPES {
            let wal = wal_bytes(1, &record_with_length(1, record_type, 16));
            assert_eq!(classify(&wal), WalRecords::WithLengths, "{record_type}");
            // Cut inside the first record: no commit in it.
            assert_eq!(
                classify(&wal[..wal.len() - 1]),
                WalRecords::None,
                "{record_type} torn"
            );
        }
        // Another first record type, a zero length, a huge length.
        let wal = wal_bytes(1, &record_with_length(1, 2, 16));
        assert_eq!(classify(&wal), WalRecords::Other, "COMMIT first");
        for length in [0, WAL_MAX_FIRST_RECORD_LEN] {
            let mut wal = wal_bytes(1, &length.to_le_bytes());
            wal.extend_from_slice(&[1; 64]);
            assert_eq!(classify(&wal), WalRecords::Other, "{length}");
        }
        // A header and less than a record.
        assert_eq!(classify(&wal_bytes(1, &[1; 8])), WalRecords::None);

        // Without checksums the formats cannot be told apart, so anything
        // past the header counts as unreplayable, a well-formed 0.18+ record
        // included; only a bare header holds nothing.
        assert_eq!(classify(&wal_bytes(0, &[])), WalRecords::None);
        for record_type in WAL_FIRST_RECORD_TYPES {
            let wal = wal_bytes(0, &record_with_length(0, record_type, 16));
            assert_eq!(classify(&wal), WalRecords::Other, "unchecked {record_type}");
        }
        assert_eq!(classify(&wal_bytes(0, &[1])), WalRecords::Other);
        // An lbug 0.12-0.17 WAL without checksums: BEGIN_TRANSACTION, then
        // the next record's type and payload, read as a length. Large here,
        // and small enough to pass for a 0.18+ length in the second case
        // (`01 03 05 00 00 00 00 00 01`: length 0x050301, then type 1).
        let mut legacy = wal_bytes(0, &[1, 3]);
        legacy.extend_from_slice(&[0x40; 64]);
        assert_eq!(classify(&legacy), WalRecords::Other);
        let mut small = wal_bytes(0, &[1, 3, 5, 0, 0, 0, 0, 0, 1]);
        small.extend_from_slice(&[0; 0x0006_0000]);
        assert_eq!(classify(&small), WalRecords::Other);
        // Shorter than the header, or an unknown checksum flag.
        assert_eq!(classify(&[0xab; 10]), WalRecords::None);
        assert_eq!(
            classify(&wal_bytes(2, &record_with_length(1, 1, 16))),
            WalRecords::Other
        );
    }

    /// The engine's catalog-read failures, as it words them (upstream
    /// `src/common/serializer/deserializer.cpp` and
    /// `src/catalog/catalog_entry/catalog_entry.cpp`).
    const CORRUPTED_DATA: &str = "Runtime exception: Corrupted data: read a length of \
                                  7016996765293437281 at offset 3604, but only 812 bytes \
                                  remain.";
    const CORRUPTED_CATALOG: &str =
        "Runtime exception: Corrupted catalog: unknown catalog entry type 115.";
    /// Errors that say nothing about the store's format: a
    /// `graph.ladybug.max_db_size` below the engine's minimum, and a
    /// truncated store.
    const BUFFER_MANAGER: &str = "Buffer manager exception: The given max db size should be at \
                                  least 8388608 bytes.";
    const CHECKPOINTING: &str = "Runtime exception: Cannot read checkpoint: catalog page \
                                 range starts at 1 and spans 1 pages, outside the database \
                                 file with 1 pages. The database may be checkpointing; \
                                 please retry later.";

    #[test]
    fn open_error_explains_the_residual_0_14_case() {
        // Version 40 with the 0.15+ marker, and a catalog the engine cannot
        // read: the residual lbug 0.14 cases, with either engine text.
        for engine_error in [CORRUPTED_DATA, CORRUPTED_CATALOG] {
            let message = open_error_with(Some(40), HEADER_FORMAT_LBUG_0_15, engine_error);
            assert!(
                message.starts_with("Failed to create database: Runtime exception: Corrupted "),
                "{message}"
            );
            for needle in [
                "has storage version 40 with the lbug 0.15+ header marker",
                "opened and checkpointed",
                "by chance",
                "the store was not modified",
                "run cognify again",
                LBUG_014_STORES_DOC,
            ] {
                assert!(message.contains(needle), "missing {needle:?}: {message}");
            }
        }
    }

    #[test]
    fn open_error_passes_errors_that_are_not_about_the_format_through() {
        // A healthy version-40 store with the marker (a real lbug 0.15/0.16
        // store), a 0.14 store, older and current stores: a configuration
        // error or a checkpoint in progress must not read as a broken store,
        // and must not come with advice to delete it.
        for engine_error in [
            BUFFER_MANAGER,
            CHECKPOINTING,
            "Runtime exception: something",
        ] {
            for (version, format) in [
                (Some(40), HEADER_FORMAT_LBUG_0_15),
                (Some(40), 0),
                (Some(47), HEADER_FORMAT_LBUG_0_15),
                (Some(53), HEADER_FORMAT_LBUG_0_15),
                (Some(LBUG_STORAGE_VERSION), HEADER_FORMAT_LBUG_0_15),
                (None, 0),
            ] {
                assert_eq!(
                    open_error_with(version, format, engine_error),
                    format!("Failed to create database: {engine_error}"),
                    "version {version:?}, format {format}"
                );
            }
        }
    }

    #[test]
    fn open_error_advises_a_rebuild_for_a_0_14_store_without_the_marker() {
        // The engine reads such a store without the `graphs` set; a catalog
        // failure is not the residual case, so no claims about the cause or
        // the file.
        let message = open_error_for(Some(40), CORRUPTED_DATA);
        assert!(message.contains("has storage version 40"), "{message}");
        assert!(message.contains("older Ladybug"), "{message}");
        assert!(message.contains("could not read its catalog"), "{message}");
        assert!(message.contains("run cognify again"), "{message}");
        assert!(!message.contains("not modified"), "{message}");
        assert!(!message.contains("header marker"), "{message}");
    }

    #[test]
    fn open_error_passes_io_errors_through_whatever_the_version() {
        let lock = "IO exception: Could not set lock on file : /x/graph (Lock is held by \
                    PID 42) (Error: Resource temporarily unavailable)";
        for version in [
            Some(40),
            Some(47),
            Some(54),
            Some(LBUG_STORAGE_VERSION + 1),
            None,
        ] {
            assert_eq!(
                open_error_for(version, lock),
                format!("Failed to create database: {lock}"),
                "version {version:?}"
            );
        }
    }

    #[test]
    fn open_error_advises_a_rebuild_for_other_older_versions_without_claims() {
        for version in [47, 53] {
            let message = open_error_for(Some(version), CORRUPTED_CATALOG);
            assert!(
                message.contains(&format!("has storage version {version}")),
                "{message}"
            );
            assert!(message.contains("older Ladybug"), "{message}");
            assert!(message.contains("run cognify again"), "{message}");
            assert!(!message.contains("not modified"), "{message}");
            assert!(!message.contains("lbug 0.14"), "{message}");
        }
    }

    #[test]
    fn open_error_names_a_newer_engine_without_delete_advice() {
        let message = open_error_for(
            Some(LBUG_STORAGE_VERSION + 1),
            "Runtime exception: Trying to read a database file with a different version.",
        );
        assert!(message.contains("newer Ladybug"), "{message}");
        assert!(message.contains("Upgrade cognee"), "{message}");
        assert!(!message.contains("older"), "{message}");
        assert!(!message.contains("delete"), "{message}");
    }

    #[test]
    fn open_error_adds_nothing_for_the_current_version_or_no_header() {
        for version in [Some(LBUG_STORAGE_VERSION), None] {
            for engine_error in ["boom", CORRUPTED_DATA] {
                assert_eq!(
                    open_error_for(version, engine_error),
                    format!("Failed to create database: {engine_error}"),
                    "version {version:?}"
                );
            }
        }
    }

    /// Simple test node for testing batch operations
    #[derive(Debug, Clone, Serialize)]
    struct TestNode {
        id: String,
        name: String,
        data_type: String,
        created_at: String,
        updated_at: String,
        value: i32,
    }

    impl TestNode {
        fn new(id: &str, name: &str, value: i32) -> Self {
            let now = chrono::Utc::now().to_rfc3339();
            Self {
                id: id.to_string(),
                name: name.to_string(),
                data_type: "TestNode".to_string(),
                created_at: now.clone(),
                updated_at: now,
                value,
            }
        }
    }

    async fn setup_adapter() -> (LadybugAdapter, TempDir) {
        let temp_dir = TempDir::new().unwrap();
        let db_path = temp_dir.path().join("test.db");
        let adapter = LadybugAdapter::new(db_path.to_str().unwrap())
            .await
            .unwrap();
        adapter.initialize().await.unwrap();
        (adapter, temp_dir)
    }

    /// `query_read_only` runs a read and refuses every write — single
    /// statements, a read followed by a write, and statements lbug classes
    /// as read-only although they write or read files — leaving the graph
    /// and the filesystem as they were (SDK-2000).
    #[tokio::test]
    #[serial]
    async fn query_read_only_runs_reads_and_refuses_writes() {
        let (adapter, dir) = setup_adapter().await;
        adapter
            .add_nodes_raw(vec![json!({"id": "a", "name": "original", "type": "T"})])
            .await
            .unwrap();

        let rows = adapter
            .query_read_only("MATCH (n:Node) RETURN n.id, n.name", None)
            .await
            .unwrap();
        assert_eq!(rows, vec![vec![json!("a"), json!("original")]]);
        let tables = adapter
            .query_read_only("CALL show_tables() RETURN *", None)
            .await
            .unwrap();
        assert!(!tables.is_empty());

        let file = dir.path().join("out.csv");
        let export = dir.path().join("export");
        // A file that exists, so a LOAD FROM that slips past the keyword scan
        // would return its rows rather than fail on a missing file.
        let secret = dir.path().join("secret.csv");
        std::fs::write(&secret, "top,secret\n").unwrap();
        let secret = secret.display();
        let refused = [
            "CREATE (n:Node {id: 'x', name: 'x', type: 'T'})".to_string(),
            "MATCH (n:Node) SET n.name = 'changed'".into(),
            "MATCH (n:Node) DETACH DELETE n".into(),
            "MERGE (n:Node {id: 'z'})".into(),
            "MATCH (n) RETURN n; MATCH (n:Node) DETACH DELETE n".into(),
            "MATCH (n:Node) DETACH DELETE n; MATCH (n) RETURN n".into(),
            format!("COPY (MATCH (n:Node) RETURN n.id) TO '{}'", file.display()),
            format!("EXPORT DATABASE '{}'", export.display()),
            format!("LOAD FROM '{}' RETURN *", file.display()),
            format!(
                "MATCH (n:Node) WITH n LOAD FROM '{}' RETURN *",
                file.display()
            ),
            "/* read */ install fts".into(),
            "LOAD EXTENSION fts".into(),
            "ATTACH 'other.db' AS other (dbtype lbug)".into(),
            "USE other".into(),
            "CALL checkpoint_threshold = 1".into(),
            "CALL project_graph('g', ['Node'], [])".into(),
            "CHECKPOINT".into(),
            "CREATE NODE TABLE Other(id STRING, PRIMARY KEY(id))".into(),
            // lbug's lexer ends a number at the first letter and needs no
            // space before a clause, so a keyword glued to a number, a
            // parameter or a comment is still that keyword.
            format!("MATCH (n) WITH n LIMIT 1LOAD FROM '{secret}' RETURN *"),
            format!("MATCH (n) WITH n SKIP 0LOAD FROM '{secret}' RETURN *"),
            format!("MATCH (n) WITH n WHERE 2.0 > 1.5LOAD FROM '{secret}' RETURN *"),
            format!("MATCH (n) WITH n WHERE 1e6 > 1e5LOAD FROM '{secret}' RETURN *"),
            format!("MATCH (n) WITH n WHERE $1LOAD FROM '{secret}' RETURN *"),
            format!("MATCH (n) WITH n LIMIT 1/* c */LOAD FROM '{secret}' RETURN *"),
            format!("MATCH (n) WITH n, 'x'LOAD FROM '{secret}' RETURN *"),
            format!("MATCH (n) WITH n, `x`LOAD FROM '{secret}' RETURN *"),
        ];
        for query in &refused {
            let result = adapter.query_read_only(query, None).await;
            assert!(result.is_err(), "{query:?} ran: {result:?}");
        }

        let rows = adapter
            .execute_query("MATCH (n) RETURN n.id, n.name")
            .unwrap();
        assert_eq!(rows, vec![vec![json!("a"), json!("original")]]);
        assert!(!file.exists(), "COPY TO wrote a file");
        assert!(!export.exists(), "EXPORT DATABASE wrote a directory");
        let tables = adapter
            .execute_query("CALL show_tables() RETURN name")
            .unwrap();
        assert!(tables.contains(&vec![json!("Node")]), "{tables:?}");
        assert!(
            !tables.contains(&vec![json!("Other")]),
            "a table was created: {tables:?}"
        );
    }

    /// The keyword scan ignores words inside literals, comments, backquoted
    /// names and property access, and refuses them everywhere else.
    #[test]
    fn side_effect_scan_skips_literals_and_properties() {
        for allowed in [
            "MATCH (n:Node) WHERE n.name = 'COPY TO x' RETURN n.id",
            "MATCH (n:Node) WHERE n.name = \"it\\\"s LOAD\" RETURN n.id",
            "MATCH (n:Node) RETURN n.load, n.use // EXPORT\n",
            "MATCH (n:`USE`) /* ATTACH */ RETURN n",
            "CALL show_tables() RETURN *",
        ] {
            assert!(
                refuse_side_effecting_statement(allowed).is_ok(),
                "{allowed:?}"
            );
        }
        for refused in [
            "copy (MATCH (n) RETURN n) TO '/tmp/x.csv'",
            "  Export Database '/tmp/x'",
            "MATCH (n) WITH n LOAD WITH HEADERS (a STRING) FROM 'x.csv' RETURN a",
            "CALL threads = 1",
            "CALL `project_graph`('g', ['Node'], [])",
            "CALL drop_fts_index('Node', 'idx')",
        ] {
            assert!(
                refuse_side_effecting_statement(refused).is_err(),
                "{refused:?}"
            );
        }
    }

    /// Tokens split where lbug's lexer splits them (Cypher.g4): a number
    /// stops at the first letter, a `$` parameter is one token, a line
    /// comment ends at `\r` or `\n` and a block comment lbug cannot close is
    /// not a comment, so a keyword glued to any of them is still seen.
    #[test]
    fn cypher_tokens_split_numbers_and_parameters_as_lbug_does() {
        let load = CypherToken::Word {
            text: "LOAD".to_string(),
            after_dot: false,
        };
        for glued in [
            "LIMIT 1LOAD",
            "LIMIT 0LOAD",
            "LIMIT 1.5LOAD",
            "LIMIT 1e5LOAD",
            "LIMIT 1.5e-3LOAD",
            "LIMIT .5LOAD",
            "LIMIT $1LOAD",
            "LIMIT $p LOAD",
            "LIMIT 1// x\rLOAD",
            "LIMIT 1 /* **/ LOAD",
            "LIMIT 1 /* unterminated LOAD",
        ] {
            let tokens = cypher_tokens(glued);
            assert!(tokens.contains(&load), "{glued:?}: {tokens:?}");
            assert!(
                refuse_side_effecting_statement(&format!("MATCH (n) WITH n {glued} FROM 'f'"))
                    .is_err(),
                "{glued:?}"
            );
        }
        // A word may contain digits after its first letter, and a parameter
        // or a property may be named like a keyword.
        for not_keyword in ["x1LOAD", "$LOAD", "$load2", "n.load", "n.1"] {
            let tokens = cypher_tokens(not_keyword);
            assert!(!tokens.contains(&load), "{not_keyword:?}: {tokens:?}");
        }
        assert_eq!(
            cypher_tokens("1.5e-3LOAD $p"),
            vec![CypherToken::Number, load, CypherToken::Parameter,]
        );
    }

    /// A repeated id in one `add_nodes_raw` call: the `created_at` column
    /// comes from the first occurrence (it is set only `ON CREATE`, so one-by-
    /// one MERGEs keep it), everything else from the last.
    #[tokio::test]
    #[serial]
    async fn repeated_id_keeps_the_first_created_at_column() {
        let (adapter, _dir) = setup_adapter().await;
        adapter
            .add_nodes_raw(vec![
                json!({"id": "x", "name": "first", "type": "T", "created_at": "2020-01-01T00:00:00Z"}),
                json!({"id": "y", "name": "other", "type": "T"}),
                json!({"id": "x", "name": "last", "type": "T", "created_at": "2024-06-01T00:00:00Z"}),
            ])
            .await
            .unwrap();
        let rows = adapter
            .execute_query("MATCH (n:Node) WHERE n.id = 'x' RETURN n.name, n.created_at")
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0][0], json!("last"));
        let created = rows[0][1].as_str().unwrap_or_default().to_string();
        assert!(
            created.starts_with("2020-01-01"),
            "created_at column: {created:?}"
        );
    }

    /// Ladybug keeps keys that differ only by a NUL byte distinct, so the
    /// batch dedup keys on the raw strings (Postgres, whose text drops NULs,
    /// keys on the sanitized ones). Two such edges in one batch are two edges,
    /// and the write succeeds.
    #[tokio::test]
    #[serial]
    async fn nul_distinct_keys_stay_distinct_in_one_batch() {
        let (adapter, _dir) = setup_adapter().await;
        adapter
            .add_nodes_raw(vec![
                json!({"id": "a", "type": "T"}),
                json!({"id": "b", "type": "T"}),
                json!({"id": "n\u{0}", "type": "X"}),
                json!({"id": "n", "type": "Y"}),
            ])
            .await
            .unwrap();
        adapter
            .add_edges(&[
                ("a".into(), "b".into(), "r\u{0}x".into(), HashMap::new()),
                ("a".into(), "b".into(), "rx".into(), HashMap::new()),
            ])
            .await
            .unwrap();
        let (nodes, edges) = adapter.get_graph_data().await.unwrap();
        assert_eq!(nodes.len(), 4);
        let mut rels: Vec<String> = edges.into_iter().map(|e| e.2).collect();
        rels.sort();
        assert_eq!(rels, vec!["r\u{0}x".to_string(), "rx".to_string()]);
    }

    /// Regression: lbug supports a single batched `UNWIND … MERGE` (inline
    /// struct list) and it is idempotent — the basis for the batched
    /// `add_nodes_raw`/`add_edges` upserts that replaced per-item exists-check
    /// + CREATE/SET.
    #[tokio::test]
    #[serial]
    async fn ladybug_supports_idempotent_unwind_merge_batch() {
        let temp_dir = TempDir::new().unwrap();
        let db_path = temp_dir.path().join("merge.db");
        let config = SystemConfig::default().max_db_size(DEFAULT_MAX_DB_SIZE);
        let db = Database::new(db_path.to_str().unwrap(), config).unwrap();
        let conn = Connection::new(&db).unwrap();
        conn.query(
            "CREATE NODE TABLE IF NOT EXISTS Node(id STRING PRIMARY KEY, name STRING, \
             type STRING, created_at TIMESTAMP, updated_at TIMESTAMP, properties STRING)",
        )
        .unwrap();

        let batch = r#"
            UNWIND [
              {id:'a', name:'Alice', type:'P', properties:'{}', created_at:'2026-01-01 00:00:00.000000', updated_at:'2026-01-01 00:00:00.000000'},
              {id:'b', name:'Bob',   type:'P', properties:'{}', created_at:'2026-01-01 00:00:00.000000', updated_at:'2026-01-01 00:00:00.000000'}
            ] AS node
            MERGE (n:Node {id: node.id})
            ON CREATE SET n.name = node.name, n.type = node.type,
                n.created_at = timestamp(node.created_at), n.updated_at = timestamp(node.updated_at),
                n.properties = node.properties
            ON MATCH SET n.name = node.name, n.type = node.type,
                n.updated_at = timestamp(node.updated_at), n.properties = node.properties
        "#;

        conn.query(batch)
            .expect("UNWIND+MERGE batch should be supported by lbug");
        // Run again — MERGE must be idempotent (no duplicate-PK error, still 2 nodes).
        conn.query(batch)
            .expect("re-running MERGE batch must not error");

        let count = conn
            .query("MATCH (n:Node) RETURN COUNT(n) AS c")
            .unwrap()
            .next()
            .and_then(|row| row.unwrap().into_iter().next())
            .and_then(|v| match v {
                LbugValue::Int64(c) => Some(c),
                LbugValue::Int32(c) => Some(c as i64),
                LbugValue::UInt64(c) => Some(c as i64),
                _ => None,
            })
            .unwrap();
        assert_eq!(count, 2, "MERGE must upsert, not duplicate");
    }

    /// Regression for the engine bug behind the lbug 0.14 → 0.23 bump: lbug
    /// 0.14.1 corrupted REL string properties at `CHECKPOINT`. Once a store
    /// held roughly a thousand nodes, existing `EDGE` rows read back another
    /// row's `relationship_name` (endpoints stayed correct), so every
    /// `WHERE r.relationship_name = …` lookup and the `has_edges`/`add_edges`
    /// dedup keyed on it went silently wrong.
    ///
    /// Raw Cypher on this adapter's two-table shape and `UNWIND … MERGE`
    /// statements, no adapter code. Per round: `DETACH DELETE` one live node,
    /// upsert 40 nodes and their rels, `CHECKPOINT`, read every rel back and
    /// compare with what was written. On 0.14.1 seeds 3 and 7 diverge after
    /// checkpoint 26–30 (~1.1k nodes); 50 rounds per seed leave a margin.
    #[tokio::test]
    #[serial]
    async fn rel_properties_survive_repeated_checkpoints() {
        use std::collections::BTreeSet;

        const ROUNDS: u64 = 50;
        const PER_ROUND: u64 = 40;

        for seed in [3u64, 7] {
            let temp_dir = TempDir::new().unwrap();
            let config = SystemConfig::default().max_db_size(DEFAULT_MAX_DB_SIZE);
            let db = Database::new(
                temp_dir.path().join("checkpoint.db").to_str().unwrap(),
                config,
            )
            .unwrap();
            let conn = Connection::new(&db).unwrap();
            conn.query(
                "CREATE NODE TABLE Node(id STRING PRIMARY KEY, name STRING, type STRING, \
                 properties STRING)",
            )
            .unwrap();
            conn.query(
                "CREATE REL TABLE EDGE(FROM Node TO Node, relationship_name STRING, \
                 properties STRING)",
            )
            .unwrap();

            // xorshift64: deterministic, so a failure names a reproducible round.
            let mut state = seed | 1;
            let mut rnd = move |n: u64| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                state % n
            };

            let mut expected: BTreeSet<(u64, u64, String)> = BTreeSet::new();
            let mut live: Vec<u64> = Vec::new();
            let mut next = 0u64;
            for round in 0..ROUNDS {
                if !live.is_empty() {
                    let gone = live.swap_remove(rnd(live.len() as u64) as usize);
                    conn.query(&format!(
                        "MATCH (n:Node) WHERE n.id = 'n{gone}' DETACH DELETE n"
                    ))
                    .unwrap();
                    expected.retain(|(from, to, _)| *from != gone && *to != gone);
                }

                let nodes: Vec<String> = (next..next + PER_ROUND)
                    .map(|k| {
                        format!("{{id:'n{k}', name:'n{k}', type:'Entity', properties:'{{}}'}}")
                    })
                    .collect();
                conn.query(&format!(
                    "UNWIND [{}] AS node MERGE (n:Node {{id: node.id}}) \
                     ON CREATE SET n.name = node.name, n.type = node.type, \
                     n.properties = node.properties",
                    nodes.join(",")
                ))
                .unwrap();

                let mut edges = Vec::new();
                for k in 0..PER_ROUND {
                    let (from, to) = (next + k, next + rnd(PER_ROUND));
                    let name = format!("r{}", rnd(500));
                    if expected.insert((from, to, name.clone())) {
                        edges.push(format!("{{f:'n{from}', t:'n{to}', r:'{name}', p:'{{}}'}}"));
                    }
                }
                conn.query(&format!(
                    "UNWIND [{}] AS e MATCH (a:Node), (b:Node) WHERE a.id = e.f AND b.id = e.t \
                     MERGE (a)-[r:EDGE {{relationship_name: e.r}}]->(b) \
                     ON CREATE SET r.properties = e.p",
                    edges.join(",")
                ))
                .unwrap();
                live.extend(next..next + PER_ROUND);
                next += PER_ROUND;

                conn.query("CHECKPOINT").unwrap();

                let id = |v: &LbugValue| match v {
                    LbugValue::String(s) => s[1..].parse::<u64>().unwrap(),
                    other => panic!("node id is not a string: {other:?}"),
                };
                let mut actual: BTreeSet<(u64, u64, String)> = BTreeSet::new();
                let mut rows = 0usize;
                for row in conn
                    .query(
                        "MATCH (a:Node)-[r:EDGE]->(b:Node) \
                         RETURN a.id, b.id, r.relationship_name",
                    )
                    .unwrap()
                {
                    let row = row.unwrap();
                    let name = match &row[2] {
                        LbugValue::String(s) => s.clone(),
                        other => format!("{other}"),
                    };
                    actual.insert((id(&row[0]), id(&row[1]), name));
                    rows += 1;
                }
                let wrong = actual.difference(&expected).count();
                let missing = expected.difference(&actual).count();
                assert!(
                    wrong == 0 && missing == 0 && rows == expected.len(),
                    "seed {seed}: rels diverged after CHECKPOINT {round} ({next} nodes \
                     written): {wrong} read back under a name never written, {missing} \
                     written rels missing, {rows} rows read for {} written",
                    expected.len()
                );
            }
        }
    }

    #[tokio::test]
    #[serial]
    async fn test_adapter_creation() {
        let temp_dir = TempDir::new().unwrap();
        let db_path = temp_dir.path().join("test.db");

        let adapter = LadybugAdapter::new(db_path.to_str().unwrap()).await;
        assert!(adapter.is_ok());
    }

    #[tokio::test]
    #[serial]
    async fn test_initialize() {
        let temp_dir = TempDir::new().unwrap();
        let db_path = temp_dir.path().join("test_init.db");

        let adapter = LadybugAdapter::new(db_path.to_str().unwrap())
            .await
            .unwrap();
        let result = adapter.initialize().await;
        if let Err(e) = &result {
            eprintln!("Initialization error: {e:?}");
        }
        assert!(result.is_ok());
    }

    #[tokio::test]
    #[serial]
    async fn test_batch_insert_empty() {
        let (adapter, _temp_dir) = setup_adapter().await;

        // Test with empty slice
        let nodes: Vec<&TestNode> = vec![];
        let result = adapter.add_nodes(&nodes).await;
        assert!(result.is_ok());

        // Verify no nodes were added
        assert!(adapter.is_empty().await.unwrap());
    }

    #[tokio::test]
    #[serial]
    async fn test_batch_insert_single_node() {
        let (adapter, _temp_dir) = setup_adapter().await;

        let node = TestNode::new("test-1", "Node 1", 100);
        let nodes = vec![&node];

        let result = adapter.add_nodes(&nodes).await;
        assert!(result.is_ok());

        // Verify node was added
        assert!(!adapter.is_empty().await.unwrap());
        assert!(adapter.has_node("test-1").await.unwrap());
    }

    #[tokio::test]
    #[serial]
    async fn test_batch_insert_ten_nodes() {
        let (adapter, _temp_dir) = setup_adapter().await;

        let nodes: Vec<TestNode> = (0..10)
            .map(|i| TestNode::new(&format!("test-{i}"), &format!("Node {i}"), i * 10))
            .collect();
        let node_refs: Vec<&TestNode> = nodes.iter().collect();

        let result = adapter.add_nodes(&node_refs).await;
        assert!(result.is_ok());

        // Verify all nodes were added
        for i in 0..10 {
            assert!(
                adapter.has_node(&format!("test-{i}")).await.unwrap(),
                "Node test-{i} should exist"
            );
        }

        // Check total count
        let metrics = adapter.get_graph_metrics(false).await.unwrap();
        assert_eq!(metrics.get("node_count").unwrap().as_i64().unwrap(), 10);
    }

    #[tokio::test]
    #[serial]
    async fn test_batch_insert_hundred_nodes() {
        let (adapter, _temp_dir) = setup_adapter().await;

        let nodes: Vec<TestNode> = (0..100)
            .map(|i| TestNode::new(&format!("test-{i}"), &format!("Node {i}"), i * 10))
            .collect();
        let node_refs: Vec<&TestNode> = nodes.iter().collect();

        let result = adapter.add_nodes(&node_refs).await;
        assert!(result.is_ok());

        // Verify count
        let metrics = adapter.get_graph_metrics(false).await.unwrap();
        assert_eq!(metrics.get("node_count").unwrap().as_i64().unwrap(), 100);

        // Spot check a few nodes
        assert!(adapter.has_node("test-0").await.unwrap());
        assert!(adapter.has_node("test-50").await.unwrap());
        assert!(adapter.has_node("test-99").await.unwrap());
    }

    #[tokio::test]
    #[serial]
    async fn test_batch_insert_thousand_nodes() {
        let (adapter, _temp_dir) = setup_adapter().await;

        let nodes: Vec<TestNode> = (0..1000)
            .map(|i| TestNode::new(&format!("test-{i}"), &format!("Node {i}"), i * 10))
            .collect();
        let node_refs: Vec<&TestNode> = nodes.iter().collect();

        let result = adapter.add_nodes(&node_refs).await;
        assert!(result.is_ok());

        // Verify count (should process in chunks of 500)
        let metrics = adapter.get_graph_metrics(false).await.unwrap();
        assert_eq!(metrics.get("node_count").unwrap().as_i64().unwrap(), 1000);

        // Spot check nodes across batch boundaries
        assert!(adapter.has_node("test-0").await.unwrap());
        assert!(adapter.has_node("test-499").await.unwrap()); // Last of first batch
        assert!(adapter.has_node("test-500").await.unwrap()); // First of second batch
        assert!(adapter.has_node("test-999").await.unwrap());
    }

    #[tokio::test]
    #[serial]
    async fn test_batch_insert_preserves_data() {
        let (adapter, _temp_dir) = setup_adapter().await;

        let nodes: Vec<TestNode> = vec![
            TestNode::new("test-a", "Alice", 100),
            TestNode::new("test-b", "Bob", 200),
            TestNode::new("test-c", "Charlie", 300),
        ];
        let node_refs: Vec<&TestNode> = nodes.iter().collect();

        adapter.add_nodes(&node_refs).await.unwrap();

        // Verify node data is preserved
        let alice = adapter.get_node("test-a").await.unwrap().unwrap();
        assert_eq!(alice.get("id").unwrap().as_str().unwrap(), "test-a");
        assert_eq!(alice.get("name").unwrap().as_str().unwrap(), "Alice");
        assert_eq!(alice.get("value").unwrap().as_i64().unwrap(), 100);

        let bob = adapter.get_node("test-b").await.unwrap().unwrap();
        assert_eq!(bob.get("name").unwrap().as_str().unwrap(), "Bob");
        assert_eq!(bob.get("value").unwrap().as_i64().unwrap(), 200);

        let charlie = adapter.get_node("test-c").await.unwrap().unwrap();
        assert_eq!(charlie.get("name").unwrap().as_str().unwrap(), "Charlie");
        assert_eq!(charlie.get("value").unwrap().as_i64().unwrap(), 300);
    }

    #[tokio::test]
    #[serial]
    async fn test_add_node_upserts_duplicate_id() {
        let (adapter, _temp_dir) = setup_adapter().await;

        let original = TestNode::new("dup-node", "Original", 100);
        let replacement = TestNode::new("dup-node", "Updated", 200);

        adapter.add_node(&original).await.unwrap();
        adapter.add_node(&replacement).await.unwrap();

        let node = adapter.get_node("dup-node").await.unwrap().unwrap();
        assert_eq!(node.get("name").unwrap().as_str().unwrap(), "Updated");
        assert_eq!(node.get("value").unwrap().as_i64().unwrap(), 200);

        let metrics = adapter.get_graph_metrics(false).await.unwrap();
        assert_eq!(metrics.get("node_count").unwrap().as_i64().unwrap(), 1);
    }

    #[tokio::test]
    #[serial]
    async fn test_batch_vs_sequential_equivalence() {
        // Create two adapters
        let (adapter_batch, _temp_dir_batch) = setup_adapter().await;
        let (adapter_seq, _temp_dir_seq) = setup_adapter().await;

        let nodes: Vec<TestNode> = (0..20)
            .map(|i| TestNode::new(&format!("test-{i}"), &format!("Node {i}"), i * 10))
            .collect();
        let node_refs: Vec<&TestNode> = nodes.iter().collect();

        // Batch insert
        adapter_batch.add_nodes(&node_refs).await.unwrap();

        // Sequential insert
        for node in &node_refs {
            adapter_seq.add_node(node).await.unwrap();
        }

        // Both should have same node count
        let metrics_batch = adapter_batch.get_graph_metrics(false).await.unwrap();
        let metrics_seq = adapter_seq.get_graph_metrics(false).await.unwrap();

        assert_eq!(
            metrics_batch.get("node_count").unwrap(),
            metrics_seq.get("node_count").unwrap()
        );

        // Spot check that same nodes exist in both
        for i in 0..20 {
            let node_id = format!("test-{i}");
            assert!(adapter_batch.has_node(&node_id).await.unwrap());
            assert!(adapter_seq.has_node(&node_id).await.unwrap());
        }
    }

    // Tests for get_connections()
    #[tokio::test]
    #[serial]
    async fn test_get_connections_node_with_no_connections() {
        let (adapter, _temp_dir) = setup_adapter().await;

        let node = TestNode::new("isolated", "Isolated Node", 42);
        adapter.add_node(&node).await.unwrap();

        let connections = adapter.get_connections("isolated").await.unwrap();
        assert_eq!(connections.len(), 0);
    }

    #[tokio::test]
    #[serial]
    async fn test_get_connections_outgoing_only() {
        let (adapter, _temp_dir) = setup_adapter().await;

        // Create nodes
        let node_a = TestNode::new("node-a", "Node A", 1);
        let node_b = TestNode::new("node-b", "Node B", 2);
        adapter.add_node(&node_a).await.unwrap();
        adapter.add_node(&node_b).await.unwrap();

        // Add edge A -> B
        adapter
            .add_edge("node-a", "node-b", "points_to", None)
            .await
            .unwrap();

        let connections = adapter.get_connections("node-a").await.unwrap();
        assert_eq!(connections.len(), 1);

        let (source, edge_props, target) = &connections[0];
        assert_eq!(source.get("id").unwrap().as_str().unwrap(), "node-a");
        assert_eq!(target.get("id").unwrap().as_str().unwrap(), "node-b");
        assert_eq!(
            edge_props
                .get("relationship_name")
                .unwrap()
                .as_str()
                .unwrap(),
            "points_to"
        );
    }

    #[tokio::test]
    #[serial]
    async fn test_get_connections_incoming_only() {
        let (adapter, _temp_dir) = setup_adapter().await;

        let node_a = TestNode::new("node-a", "Node A", 1);
        let node_b = TestNode::new("node-b", "Node B", 2);
        adapter.add_node(&node_a).await.unwrap();
        adapter.add_node(&node_b).await.unwrap();

        // Add edge A -> B (so B has incoming edge)
        adapter
            .add_edge("node-a", "node-b", "points_to", None)
            .await
            .unwrap();

        let connections = adapter.get_connections("node-b").await.unwrap();
        assert_eq!(connections.len(), 1);

        let (source, _, target) = &connections[0];
        assert_eq!(source.get("id").unwrap().as_str().unwrap(), "node-b");
        assert_eq!(target.get("id").unwrap().as_str().unwrap(), "node-a");
    }

    #[tokio::test]
    #[serial]
    async fn test_get_connections_bidirectional() {
        let (adapter, _temp_dir) = setup_adapter().await;

        let node_a = TestNode::new("node-a", "Node A", 1);
        let node_b = TestNode::new("node-b", "Node B", 2);
        adapter.add_node(&node_a).await.unwrap();
        adapter.add_node(&node_b).await.unwrap();

        // Add both directions
        adapter
            .add_edge("node-a", "node-b", "knows", None)
            .await
            .unwrap();
        adapter
            .add_edge("node-b", "node-a", "knows", None)
            .await
            .unwrap();

        let connections = adapter.get_connections("node-a").await.unwrap();
        assert_eq!(connections.len(), 2);

        // Both connections should involve node-a and node-b
        for (source, _, target) in &connections {
            let source_id = source.get("id").unwrap().as_str().unwrap();
            let target_id = target.get("id").unwrap().as_str().unwrap();
            assert_eq!(source_id, "node-a");
            assert!(target_id == "node-b" || target_id == "node-a");
        }
    }

    #[tokio::test]
    #[serial]
    async fn test_get_connections_self_loop() {
        let (adapter, _temp_dir) = setup_adapter().await;

        let node = TestNode::new("node-a", "Node A", 1);
        adapter.add_node(&node).await.unwrap();

        // Self-loop
        adapter
            .add_edge("node-a", "node-a", "references", None)
            .await
            .unwrap();

        let connections = adapter.get_connections("node-a").await.unwrap();
        // Self-loop appears twice due to bidirectional pattern (once as outgoing, once as incoming)
        assert_eq!(connections.len(), 2);

        // Both should be self-references
        for (source, edge_props, target) in &connections {
            assert_eq!(source.get("id").unwrap().as_str().unwrap(), "node-a");
            assert_eq!(target.get("id").unwrap().as_str().unwrap(), "node-a");
            assert_eq!(
                edge_props
                    .get("relationship_name")
                    .unwrap()
                    .as_str()
                    .unwrap(),
                "references"
            );
        }
    }

    #[tokio::test]
    #[serial]
    async fn test_get_connections_multiple_relationship_types() {
        let (adapter, _temp_dir) = setup_adapter().await;

        let node_a = TestNode::new("node-a", "Node A", 1);
        let node_b = TestNode::new("node-b", "Node B", 2);
        adapter.add_node(&node_a).await.unwrap();
        adapter.add_node(&node_b).await.unwrap();

        // Multiple edges with different relationships
        adapter
            .add_edge("node-a", "node-b", "knows", None)
            .await
            .unwrap();
        adapter
            .add_edge("node-a", "node-b", "works_with", None)
            .await
            .unwrap();
        adapter
            .add_edge("node-a", "node-b", "lives_near", None)
            .await
            .unwrap();

        let connections = adapter.get_connections("node-a").await.unwrap();
        assert_eq!(connections.len(), 3);

        // Collect all relationship names
        let rel_names: Vec<String> = connections
            .iter()
            .map(|(_, edge_props, _)| {
                edge_props
                    .get("relationship_name")
                    .unwrap()
                    .as_str()
                    .unwrap()
                    .to_string()
            })
            .collect();

        assert!(rel_names.contains(&"knows".to_string()));
        assert!(rel_names.contains(&"works_with".to_string()));
        assert!(rel_names.contains(&"lives_near".to_string()));
    }

    #[tokio::test]
    #[serial]
    async fn test_get_connections_edge_properties() {
        let (adapter, _temp_dir) = setup_adapter().await;

        let node_a = TestNode::new("node-a", "Node A", 1);
        let node_b = TestNode::new("node-b", "Node B", 2);
        adapter.add_node(&node_a).await.unwrap();
        adapter.add_node(&node_b).await.unwrap();

        // Add edge with custom properties
        let mut props = HashMap::new();
        props.insert(Cow::Borrowed("since"), json!(2020));
        props.insert(Cow::Borrowed("strength"), json!("strong"));

        adapter
            .add_edge("node-a", "node-b", "knows", Some(props))
            .await
            .unwrap();

        let connections = adapter.get_connections("node-a").await.unwrap();
        assert_eq!(connections.len(), 1);

        let (_, edge_props, _) = &connections[0];
        assert_eq!(
            edge_props
                .get("relationship_name")
                .unwrap()
                .as_str()
                .unwrap(),
            "knows"
        );
        assert_eq!(edge_props.get("since").unwrap().as_i64().unwrap(), 2020);
        assert_eq!(
            edge_props.get("strength").unwrap().as_str().unwrap(),
            "strong"
        );
    }

    #[tokio::test]
    #[serial]
    async fn test_add_edge_upserts_duplicate_key() {
        let (adapter, _temp_dir) = setup_adapter().await;

        let node_a = TestNode::new("edge-a", "Node A", 1);
        let node_b = TestNode::new("edge-b", "Node B", 2);
        adapter.add_node(&node_a).await.unwrap();
        adapter.add_node(&node_b).await.unwrap();

        let mut original_props = HashMap::new();
        original_props.insert(Cow::Borrowed("since"), json!(2020));

        let mut replacement_props = HashMap::new();
        replacement_props.insert(Cow::Borrowed("since"), json!(2024));
        replacement_props.insert(Cow::Borrowed("strength"), json!("high"));

        adapter
            .add_edge("edge-a", "edge-b", "knows", Some(original_props))
            .await
            .unwrap();
        adapter
            .add_edge("edge-a", "edge-b", "knows", Some(replacement_props))
            .await
            .unwrap();

        let edges = adapter.get_edges("edge-a").await.unwrap();
        assert_eq!(edges.len(), 1);
        assert_eq!(edges[0].2, "knows");
        assert_eq!(edges[0].3.get("since").unwrap().as_i64().unwrap(), 2024);
        assert_eq!(
            edges[0].3.get("strength").unwrap().as_str().unwrap(),
            "high"
        );
    }

    #[tokio::test]
    #[serial]
    async fn test_concurrent_upsert_regression_single_process() {
        let (adapter, _temp_dir) = setup_adapter().await;
        let adapter = Arc::new(adapter);

        let mut node_tasks = JoinSet::new();
        for idx in 0..16 {
            let adapter = Arc::clone(&adapter);
            node_tasks.spawn(async move {
                let node = TestNode::new("race-node", &format!("Name-{idx}"), idx);
                adapter.add_node(&node).await
            });
        }

        while let Some(join_result) = node_tasks.join_next().await {
            let op_result = join_result.expect("node task should not panic");
            assert!(op_result.is_ok(), "node upsert should not fail");
        }

        let race_node = adapter
            .get_node("race-node")
            .await
            .unwrap()
            .expect("race-node should exist");
        assert!(
            race_node.get("name").and_then(|v| v.as_str()).is_some(),
            "race-node should preserve string fields"
        );

        let mut edge_tasks = JoinSet::new();
        for idx in 0..16 {
            let adapter = Arc::clone(&adapter);
            edge_tasks.spawn(async move {
                let mut props = HashMap::new();
                props.insert(Cow::Borrowed("iteration"), json!(idx));
                adapter
                    .add_edge("race-node", "race-node", "self", Some(props))
                    .await
            });
        }

        while let Some(join_result) = edge_tasks.join_next().await {
            let op_result = join_result.expect("edge task should not panic");
            assert!(op_result.is_ok(), "edge upsert should not fail");
        }

        assert!(
            adapter
                .has_edge("race-node", "race-node", "self")
                .await
                .unwrap(),
            "self edge should exist"
        );
        let metrics = adapter.get_graph_metrics(false).await.unwrap();
        assert_eq!(
            metrics.get("edge_count").unwrap().as_i64().unwrap(),
            1,
            "self edge should remain idempotent"
        );
    }

    #[tokio::test]
    #[serial]
    async fn test_get_connections_node_properties_expanded() {
        let (adapter, _temp_dir) = setup_adapter().await;

        // Create nodes with custom properties
        let node_a = TestNode::new("node-a", "Alice", 100);
        let node_b = TestNode::new("node-b", "Bob", 200);
        adapter.add_node(&node_a).await.unwrap();
        adapter.add_node(&node_b).await.unwrap();

        adapter
            .add_edge("node-a", "node-b", "knows", None)
            .await
            .unwrap();

        let connections = adapter.get_connections("node-a").await.unwrap();
        assert_eq!(connections.len(), 1);

        let (source, _, target) = &connections[0];

        // Verify source node properties
        assert_eq!(source.get("id").unwrap().as_str().unwrap(), "node-a");
        assert_eq!(source.get("name").unwrap().as_str().unwrap(), "Alice");
        assert_eq!(source.get("value").unwrap().as_i64().unwrap(), 100);

        // Verify target node properties
        assert_eq!(target.get("id").unwrap().as_str().unwrap(), "node-b");
        assert_eq!(target.get("name").unwrap().as_str().unwrap(), "Bob");
        assert_eq!(target.get("value").unwrap().as_i64().unwrap(), 200);
    }

    // Tests for get_filtered_graph_data

    #[tokio::test]
    #[serial]
    async fn test_get_filtered_graph_data_empty_filters() {
        let (adapter, _temp_dir) = setup_adapter().await;

        // Create some test nodes
        let node_a = TestNode::new("node-a", "Alice", 100);
        let node_b = TestNode::new("node-b", "Bob", 200);
        adapter.add_node(&node_a).await.unwrap();
        adapter.add_node(&node_b).await.unwrap();

        adapter
            .add_edge("node-a", "node-b", "knows", None)
            .await
            .unwrap();

        // Empty filters should return entire graph
        let filters = HashMap::new();
        let (nodes, edges) = adapter.get_filtered_graph_data(&filters).await.unwrap();

        assert_eq!(nodes.len(), 2);
        assert_eq!(edges.len(), 1);
    }

    #[tokio::test]
    #[serial]
    async fn test_get_filtered_graph_data_single_attribute_single_value() {
        let (adapter, _temp_dir) = setup_adapter().await;

        let node_a = TestNode::new("node-a", "Alice", 100);
        let node_b = TestNode::new("node-b", "Bob", 200);
        let node_c = TestNode::new("node-c", "Charlie", 300);
        adapter.add_node(&node_a).await.unwrap();
        adapter.add_node(&node_b).await.unwrap();
        adapter.add_node(&node_c).await.unwrap();

        // Filter by name = "Alice"
        let mut filters = HashMap::new();
        filters.insert(Cow::Borrowed("name"), vec![json!("Alice")]);

        let (nodes, _edges) = adapter.get_filtered_graph_data(&filters).await.unwrap();

        assert_eq!(nodes.len(), 1);
        assert_eq!(nodes[0].1.get("name").unwrap().as_str().unwrap(), "Alice");
    }

    #[tokio::test]
    #[serial]
    async fn test_get_filtered_graph_data_single_attribute_multiple_values() {
        let (adapter, _temp_dir) = setup_adapter().await;

        let node_a = TestNode::new("node-a", "Alice", 100);
        let node_b = TestNode::new("node-b", "Bob", 200);
        let node_c = TestNode::new("node-c", "Charlie", 300);
        adapter.add_node(&node_a).await.unwrap();
        adapter.add_node(&node_b).await.unwrap();
        adapter.add_node(&node_c).await.unwrap();

        // Filter by name IN ["Alice", "Charlie"] (OR logic)
        let mut filters = HashMap::new();
        filters.insert(
            Cow::Borrowed("name"),
            vec![json!("Alice"), json!("Charlie")],
        );

        let (nodes, _edges) = adapter.get_filtered_graph_data(&filters).await.unwrap();

        assert_eq!(nodes.len(), 2);
        let names: Vec<_> = nodes
            .iter()
            .map(|(_, n)| n.get("name").unwrap().as_str().unwrap())
            .collect();
        assert!(names.contains(&"Alice"));
        assert!(names.contains(&"Charlie"));
        assert!(!names.contains(&"Bob"));
    }

    #[tokio::test]
    #[serial]
    async fn test_get_filtered_graph_data_multiple_attributes_and_logic() {
        let (adapter, _temp_dir) = setup_adapter().await;

        // Create test nodes with different types
        #[derive(Serialize)]
        struct TypedNode {
            id: String,
            name: String,
            data_type: String, // This maps to the 'type' column in DB
            created_at: String,
            updated_at: String,
        }

        let node_a = TypedNode {
            id: "node-a".to_string(),
            name: "Alice".to_string(),
            data_type: "Person".to_string(),
            created_at: chrono::Utc::now().to_rfc3339(),
            updated_at: chrono::Utc::now().to_rfc3339(),
        };

        let node_b = TypedNode {
            id: "node-b".to_string(),
            name: "Bob".to_string(),
            data_type: "Person".to_string(),
            created_at: chrono::Utc::now().to_rfc3339(),
            updated_at: chrono::Utc::now().to_rfc3339(),
        };

        let node_c = TypedNode {
            id: "node-c".to_string(),
            name: "Charlie".to_string(),
            data_type: "Organization".to_string(),
            created_at: chrono::Utc::now().to_rfc3339(),
            updated_at: chrono::Utc::now().to_rfc3339(),
        };

        adapter.add_node(&node_a).await.unwrap();
        adapter.add_node(&node_b).await.unwrap();
        adapter.add_node(&node_c).await.unwrap();

        // Filter by type = "Person" AND name IN ["Alice", "Bob"] (AND logic)
        let mut filters = HashMap::new();
        filters.insert(Cow::Borrowed("type"), vec![json!("Person")]);
        filters.insert(Cow::Borrowed("name"), vec![json!("Alice"), json!("Bob")]);

        let (nodes, _edges) = adapter.get_filtered_graph_data(&filters).await.unwrap();

        assert_eq!(nodes.len(), 2);
        for (_, node) in &nodes {
            assert_eq!(node.get("type").unwrap().as_str().unwrap(), "Person");
            let name = node.get("name").unwrap().as_str().unwrap();
            assert!(name == "Alice" || name == "Bob");
        }
    }

    #[tokio::test]
    #[serial]
    async fn test_get_filtered_graph_data_property_filters() {
        let (adapter, _temp_dir) = setup_adapter().await;

        let node_a = TestNode::new("node-a", "Alice", 100);
        let node_b = TestNode::new("node-b", "Bob", 200);
        let node_c = TestNode::new("node-c", "Charlie", 100);
        adapter.add_node(&node_a).await.unwrap();
        adapter.add_node(&node_b).await.unwrap();
        adapter.add_node(&node_c).await.unwrap();

        // Filter by value = 100 (property field, filtered in Rust)
        let mut filters = HashMap::new();
        filters.insert(Cow::Borrowed("value"), vec![json!(100)]);

        let (nodes, _edges) = adapter.get_filtered_graph_data(&filters).await.unwrap();

        assert_eq!(nodes.len(), 2);
        for (_, node) in &nodes {
            assert_eq!(node.get("value").unwrap().as_i64().unwrap(), 100);
        }
    }

    #[tokio::test]
    #[serial]
    async fn test_get_filtered_graph_data_mixed_core_and_property_filters() {
        let (adapter, _temp_dir) = setup_adapter().await;

        let node_a = TestNode::new("node-a", "Alice", 100);
        let node_b = TestNode::new("node-b", "Bob", 100);
        let node_c = TestNode::new("node-c", "Charlie", 200);
        adapter.add_node(&node_a).await.unwrap();
        adapter.add_node(&node_b).await.unwrap();
        adapter.add_node(&node_c).await.unwrap();

        // Filter by name IN ["Alice", "Bob"] (core) AND value = 100 (property)
        let mut filters = HashMap::new();
        filters.insert(Cow::Borrowed("name"), vec![json!("Alice"), json!("Bob")]);
        filters.insert(Cow::Borrowed("value"), vec![json!(100)]);

        let (nodes, _edges) = adapter.get_filtered_graph_data(&filters).await.unwrap();

        assert_eq!(nodes.len(), 2);
        for (_, node) in &nodes {
            let name = node.get("name").unwrap().as_str().unwrap();
            assert!(name == "Alice" || name == "Bob");
            assert_eq!(node.get("value").unwrap().as_i64().unwrap(), 100);
        }
    }

    #[tokio::test]
    #[serial]
    async fn test_get_filtered_graph_data_no_matches() {
        let (adapter, _temp_dir) = setup_adapter().await;

        let node_a = TestNode::new("node-a", "Alice", 100);
        let node_b = TestNode::new("node-b", "Bob", 200);
        adapter.add_node(&node_a).await.unwrap();
        adapter.add_node(&node_b).await.unwrap();

        // Filter by non-existent name
        let mut filters = HashMap::new();
        filters.insert(Cow::Borrowed("name"), vec![json!("NonExistent")]);

        let (nodes, edges) = adapter.get_filtered_graph_data(&filters).await.unwrap();

        assert_eq!(nodes.len(), 0);
        assert_eq!(edges.len(), 0);
    }

    #[tokio::test]
    #[serial]
    async fn test_get_filtered_graph_data_edges_between_filtered_nodes() {
        let (adapter, _temp_dir) = setup_adapter().await;

        let node_a = TestNode::new("node-a", "Alice", 100);
        let node_b = TestNode::new("node-b", "Bob", 200);
        let node_c = TestNode::new("node-c", "Charlie", 300);
        adapter.add_node(&node_a).await.unwrap();
        adapter.add_node(&node_b).await.unwrap();
        adapter.add_node(&node_c).await.unwrap();

        // Create edges: A -> B, B -> C, A -> C
        adapter
            .add_edge("node-a", "node-b", "knows", None)
            .await
            .unwrap();
        adapter
            .add_edge("node-b", "node-c", "knows", None)
            .await
            .unwrap();
        adapter
            .add_edge("node-a", "node-c", "knows", None)
            .await
            .unwrap();

        // Filter for Alice and Bob only
        let mut filters = HashMap::new();
        filters.insert(Cow::Borrowed("name"), vec![json!("Alice"), json!("Bob")]);

        let (nodes, edges) = adapter.get_filtered_graph_data(&filters).await.unwrap();

        assert_eq!(nodes.len(), 2);
        // Only edge A -> B should be returned (both nodes in filter)
        // Edge B -> C and A -> C should NOT be returned (Charlie not in filter)
        assert_eq!(edges.len(), 1);
        assert_eq!(edges[0].0, "node-a"); // source
        assert_eq!(edges[0].1, "node-b"); // target
    }

    #[tokio::test]
    #[serial]
    async fn test_get_filtered_graph_data_multiple_relationship_types() {
        let (adapter, _temp_dir) = setup_adapter().await;

        let node_a = TestNode::new("node-a", "Alice", 100);
        let node_b = TestNode::new("node-b", "Bob", 200);
        adapter.add_node(&node_a).await.unwrap();
        adapter.add_node(&node_b).await.unwrap();

        // Create multiple edges with different relationship types
        adapter
            .add_edge("node-a", "node-b", "knows", None)
            .await
            .unwrap();
        adapter
            .add_edge("node-a", "node-b", "works_with", None)
            .await
            .unwrap();
        adapter
            .add_edge("node-a", "node-b", "friends_with", None)
            .await
            .unwrap();

        // Filter for both nodes
        let mut filters = HashMap::new();
        filters.insert(Cow::Borrowed("name"), vec![json!("Alice"), json!("Bob")]);

        let (nodes, edges) = adapter.get_filtered_graph_data(&filters).await.unwrap();

        assert_eq!(nodes.len(), 2);
        // All three edges should be returned
        assert_eq!(edges.len(), 3);

        let rel_names: Vec<_> = edges.iter().map(|(_, _, rel, _)| rel.as_str()).collect();
        assert!(rel_names.contains(&"knows"));
        assert!(rel_names.contains(&"works_with"));
        assert!(rel_names.contains(&"friends_with"));
    }

    // Tests for get_nodeset_subgraph

    #[tokio::test]
    #[serial]
    async fn test_get_nodeset_subgraph_empty_node_names() {
        let (adapter, _temp_dir) = setup_adapter().await;

        let node_a = TestNode::new("node-a", "Alice", 100);
        adapter.add_node(&node_a).await.unwrap();

        // Empty node_names should return empty result
        let (nodes, edges) = adapter
            .get_nodeset_subgraph("TestNode", &[], "OR")
            .await
            .unwrap();

        assert_eq!(nodes.len(), 0);
        assert_eq!(edges.len(), 0);
    }

    #[tokio::test]
    #[serial]
    async fn test_get_nodeset_subgraph_non_existent_type() {
        let (adapter, _temp_dir) = setup_adapter().await;

        let node_a = TestNode::new("node-a", "Alice", 100);
        adapter.add_node(&node_a).await.unwrap();

        // Non-existent type should return empty result
        let (nodes, edges) = adapter
            .get_nodeset_subgraph("NonExistentType", &["Alice".to_string()], "OR")
            .await
            .unwrap();

        assert_eq!(nodes.len(), 0);
        assert_eq!(edges.len(), 0);
    }

    #[tokio::test]
    #[serial]
    async fn test_get_nodeset_subgraph_non_existent_names() {
        let (adapter, _temp_dir) = setup_adapter().await;

        let node_a = TestNode::new("node-a", "Alice", 100);
        adapter.add_node(&node_a).await.unwrap();

        // Non-existent names should return empty result
        let (nodes, edges) = adapter
            .get_nodeset_subgraph("test", &["Bob".to_string(), "Charlie".to_string()], "OR")
            .await
            .unwrap();

        assert_eq!(nodes.len(), 0);
        assert_eq!(edges.len(), 0);
    }

    #[tokio::test]
    #[serial]
    async fn test_get_nodeset_subgraph_valid_single_node() {
        let (adapter, _temp_dir) = setup_adapter().await;

        let node_a = TestNode::new("node-a", "Alice", 100);
        let node_b = TestNode::new("node-b", "Bob", 200);
        adapter.add_node(&node_a).await.unwrap();
        adapter.add_node(&node_b).await.unwrap();

        // Get single node by type + name (no edges, so no neighbors)
        let (nodes, _edges) = adapter
            .get_nodeset_subgraph("TestNode", &["Alice".to_string()], "OR")
            .await
            .unwrap();

        assert_eq!(nodes.len(), 1);
        assert_eq!(nodes[0].1.get("name").unwrap().as_str().unwrap(), "Alice");
        assert_eq!(
            nodes[0].1.get("type").unwrap().as_str().unwrap(),
            "TestNode"
        );
    }

    #[tokio::test]
    #[serial]
    async fn test_get_nodeset_subgraph_valid_multiple_nodes() {
        let (adapter, _temp_dir) = setup_adapter().await;

        let node_a = TestNode::new("node-a", "Alice", 100);
        let node_b = TestNode::new("node-b", "Bob", 200);
        let node_c = TestNode::new("node-c", "Charlie", 300);
        adapter.add_node(&node_a).await.unwrap();
        adapter.add_node(&node_b).await.unwrap();
        adapter.add_node(&node_c).await.unwrap();

        // Get multiple nodes by type + names (no edges, so no neighbors)
        let (nodes, _edges) = adapter
            .get_nodeset_subgraph(
                "TestNode",
                &["Alice".to_string(), "Charlie".to_string()],
                "OR",
            )
            .await
            .unwrap();

        assert_eq!(nodes.len(), 2);
        let names: Vec<_> = nodes
            .iter()
            .map(|(_, n)| n.get("name").unwrap().as_str().unwrap())
            .collect();
        assert!(names.contains(&"Alice"));
        assert!(names.contains(&"Charlie"));
        assert!(!names.contains(&"Bob"));
    }

    #[tokio::test]
    #[serial]
    async fn test_get_nodeset_subgraph_edges_only_between_specified_nodes() {
        let (adapter, _temp_dir) = setup_adapter().await;

        let node_a = TestNode::new("node-a", "Alice", 100);
        let node_b = TestNode::new("node-b", "Bob", 200);
        let node_c = TestNode::new("node-c", "Charlie", 300);
        adapter.add_node(&node_a).await.unwrap();
        adapter.add_node(&node_b).await.unwrap();
        adapter.add_node(&node_c).await.unwrap();

        // Create edges: A -> B, B -> C, A -> C
        adapter
            .add_edge("node-a", "node-b", "knows", None)
            .await
            .unwrap();
        adapter
            .add_edge("node-b", "node-c", "knows", None)
            .await
            .unwrap();
        adapter
            .add_edge("node-a", "node-c", "knows", None)
            .await
            .unwrap();

        // Get subgraph for Alice and Bob — with OR mode their neighbors are also included.
        // Alice's neighbors (via A→B, A→C): Bob, Charlie
        // Bob's neighbors (via A→B, B→C): Alice, Charlie
        // Union: Alice + Bob + Charlie
        let (nodes, edges) = adapter
            .get_nodeset_subgraph("TestNode", &["Alice".to_string(), "Bob".to_string()], "OR")
            .await
            .unwrap();

        assert_eq!(nodes.len(), 3);
        // All three edges connect nodes in the subgraph: A→B, B→C, A→C
        assert_eq!(edges.len(), 3);
    }

    #[tokio::test]
    #[serial]
    async fn test_get_nodeset_subgraph_no_edges_between_nodes() {
        let (adapter, _temp_dir) = setup_adapter().await;

        let node_a = TestNode::new("node-a", "Alice", 100);
        let node_b = TestNode::new("node-b", "Bob", 200);
        adapter.add_node(&node_a).await.unwrap();
        adapter.add_node(&node_b).await.unwrap();

        // No edges created — neighbors will be empty, only primary nodes returned
        let (nodes, edges) = adapter
            .get_nodeset_subgraph("TestNode", &["Alice".to_string(), "Bob".to_string()], "OR")
            .await
            .unwrap();

        assert_eq!(nodes.len(), 2);
        assert_eq!(edges.len(), 0);
    }

    #[tokio::test]
    #[serial]
    async fn test_get_nodeset_subgraph_densely_connected() {
        let (adapter, _temp_dir) = setup_adapter().await;

        let node_a = TestNode::new("node-a", "Alice", 100);
        let node_b = TestNode::new("node-b", "Bob", 200);
        let node_c = TestNode::new("node-c", "Charlie", 300);
        adapter.add_node(&node_a).await.unwrap();
        adapter.add_node(&node_b).await.unwrap();
        adapter.add_node(&node_c).await.unwrap();

        // Create a densely connected subgraph: all pairs connected
        adapter
            .add_edge("node-a", "node-b", "knows", None)
            .await
            .unwrap();
        adapter
            .add_edge("node-b", "node-a", "knows", None)
            .await
            .unwrap();
        adapter
            .add_edge("node-a", "node-c", "knows", None)
            .await
            .unwrap();
        adapter
            .add_edge("node-c", "node-a", "knows", None)
            .await
            .unwrap();
        adapter
            .add_edge("node-b", "node-c", "knows", None)
            .await
            .unwrap();
        adapter
            .add_edge("node-c", "node-b", "knows", None)
            .await
            .unwrap();

        // Get all three nodes (OR mode — neighbors already all included in primary set)
        let (nodes, edges) = adapter
            .get_nodeset_subgraph(
                "TestNode",
                &[
                    "Alice".to_string(),
                    "Bob".to_string(),
                    "Charlie".to_string(),
                ],
                "OR",
            )
            .await
            .unwrap();

        assert_eq!(nodes.len(), 3);
        // All 6 edges should be returned
        assert_eq!(edges.len(), 6);
    }

    #[tokio::test]
    #[serial]
    async fn test_get_nodeset_subgraph_filters_by_type() {
        let (adapter, _temp_dir) = setup_adapter().await;

        // Create nodes with different types
        #[derive(Serialize)]
        struct TypedNode {
            id: String,
            name: String,
            data_type: String,
            created_at: String,
            updated_at: String,
        }

        let person_a = TypedNode {
            id: "node-a".to_string(),
            name: "Alice".to_string(),
            data_type: "Person".to_string(),
            created_at: chrono::Utc::now().to_rfc3339(),
            updated_at: chrono::Utc::now().to_rfc3339(),
        };

        let org_a = TypedNode {
            id: "node-b".to_string(),
            name: "Alice".to_string(), // Same name, different type
            data_type: "Organization".to_string(),
            created_at: chrono::Utc::now().to_rfc3339(),
            updated_at: chrono::Utc::now().to_rfc3339(),
        };

        adapter.add_node(&person_a).await.unwrap();
        adapter.add_node(&org_a).await.unwrap();

        // Get only Person type with name Alice (no edges, so no neighbors)
        let (nodes, _edges) = adapter
            .get_nodeset_subgraph("Person", &["Alice".to_string()], "OR")
            .await
            .unwrap();

        assert_eq!(nodes.len(), 1);
        assert_eq!(nodes[0].1.get("name").unwrap().as_str().unwrap(), "Alice");
        assert_eq!(nodes[0].1.get("type").unwrap().as_str().unwrap(), "Person");
    }

    // -- batched read/delete paths (issue #21) -------------------------------

    /// The batched `has_edges` must agree with the per-edge check it replaced:
    /// only stored triples come back, in input order, with properties intact.
    #[tokio::test]
    async fn delete_edge_triples_removes_only_the_named_relationships() {
        let (adapter, _temp_dir) = setup_adapter().await;
        for (id, name, n) in [("n-a", "A", 1), ("n-b", "B", 2), ("n'c", "C", 3)] {
            adapter.add_node(&TestNode::new(id, name, n)).await.unwrap();
        }
        adapter.add_edge("n-a", "n-b", "calls", None).await.unwrap();
        adapter
            .add_edge("n-a", "n-b", "imports", None)
            .await
            .unwrap();
        adapter.add_edge("n-b", "n-a", "calls", None).await.unwrap();
        adapter.add_edge("n-a", "n'c", "it's", None).await.unwrap();

        adapter
            .delete_edge_triples(&[
                ("n-a".into(), "n-b".into(), "calls".into()),
                ("n-a".into(), "n'c".into(), "it's".into()),
                ("n-x".into(), "n-y".into(), "calls".into()),
            ])
            .await
            .unwrap();

        assert!(!adapter.has_edge("n-a", "n-b", "calls").await.unwrap());
        assert!(!adapter.has_edge("n-a", "n'c", "it's").await.unwrap());
        assert!(adapter.has_edge("n-a", "n-b", "imports").await.unwrap());
        assert!(adapter.has_edge("n-b", "n-a", "calls").await.unwrap());
        for id in ["n-a", "n-b", "n'c"] {
            assert!(adapter.has_node(id).await.unwrap(), "{id} survives");
        }
        adapter.delete_edge_triples(&[]).await.unwrap();
    }

    #[tokio::test]
    #[serial]
    async fn has_edges_batched_reports_only_stored_triples() {
        let (adapter, _temp_dir) = setup_adapter().await;

        adapter
            .add_node(&TestNode::new("n-a", "A", 1))
            .await
            .unwrap();
        adapter
            .add_node(&TestNode::new("n-b", "B", 2))
            .await
            .unwrap();
        adapter
            .add_node(&TestNode::new("n-c", "C", 3))
            .await
            .unwrap();

        adapter.add_edge("n-a", "n-b", "knows", None).await.unwrap();
        adapter.add_edge("n-b", "n-c", "likes", None).await.unwrap();

        let mut props: HashMap<Cow<'static, str>, serde_json::Value> = HashMap::new();
        props.insert(Cow::Borrowed("edge_text"), json!("kept"));

        let candidates: Vec<EdgeData> = vec![
            ("n-a".into(), "n-b".into(), "knows".into(), props),
            // same pair, a relationship that was never stored
            ("n-a".into(), "n-b".into(), "likes".into(), HashMap::new()),
            ("n-b".into(), "n-c".into(), "likes".into(), HashMap::new()),
            ("n-c".into(), "n-a".into(), "knows".into(), HashMap::new()),
        ];

        let found = adapter.has_edges(&candidates).await.unwrap();

        let keys: Vec<(String, String, String)> = found
            .iter()
            .map(|e| (e.0.clone(), e.1.clone(), e.2.clone()))
            .collect();
        assert_eq!(
            keys,
            vec![
                ("n-a".to_string(), "n-b".to_string(), "knows".to_string()),
                ("n-b".to_string(), "n-c".to_string(), "likes".to_string()),
            ],
            "only stored triples, in input order"
        );
        // Properties are not part of the lookup key and must survive the filter.
        assert_eq!(found[0].3.get("edge_text").unwrap(), &json!("kept"));
    }

    /// Regression for the batched implementation specifically: the `IN`-list
    /// query matches a *superset* — any stored edge whose source, target and
    /// relationship each appear somewhere in the batch — so the client-side
    /// triple intersection is what keeps cross-products out. `(n-a, n-d)` and
    /// `(n-c, n-b)` are never stored, yet every component of both is present
    /// in the candidate lists; a broken intersection would report them.
    #[tokio::test]
    #[serial]
    async fn has_edges_batched_rejects_endpoint_cross_products() {
        let (adapter, _temp_dir) = setup_adapter().await;

        for id in ["n-a", "n-b", "n-c", "n-d"] {
            adapter.add_node(&TestNode::new(id, id, 0)).await.unwrap();
        }
        adapter.add_edge("n-a", "n-b", "rel", None).await.unwrap();
        adapter.add_edge("n-c", "n-d", "rel", None).await.unwrap();

        let candidates: Vec<EdgeData> = vec![
            ("n-a".into(), "n-d".into(), "rel".into(), HashMap::new()),
            ("n-c".into(), "n-b".into(), "rel".into(), HashMap::new()),
        ];

        let found = adapter.has_edges(&candidates).await.unwrap();
        assert!(
            found.is_empty(),
            "cross-product pairs must not be reported as existing, got {found:?}"
        );
    }

    /// A repeated candidate is reported once per occurrence, as the per-edge
    /// loop did — the caller collapses them into a set.
    #[tokio::test]
    #[serial]
    async fn has_edges_batched_preserves_duplicate_candidates() {
        let (adapter, _temp_dir) = setup_adapter().await;

        adapter
            .add_node(&TestNode::new("n-a", "A", 1))
            .await
            .unwrap();
        adapter
            .add_node(&TestNode::new("n-b", "B", 2))
            .await
            .unwrap();
        adapter.add_edge("n-a", "n-b", "knows", None).await.unwrap();

        let one: EdgeData = ("n-a".into(), "n-b".into(), "knows".into(), HashMap::new());
        let found = adapter
            .has_edges(&[one.clone(), one.clone(), one])
            .await
            .unwrap();
        assert_eq!(found.len(), 3);
    }

    #[tokio::test]
    #[serial]
    async fn has_edges_batched_handles_empty_input() {
        let (adapter, _temp_dir) = setup_adapter().await;
        assert!(adapter.has_edges(&[]).await.unwrap().is_empty());
    }

    /// Spans the 500-candidate chunk boundary: every even-numbered edge is
    /// stored, every odd one is not, so an off-by-one or a dropped chunk in the
    /// batching loop shows up as a wrong result rather than merely slower work.
    #[tokio::test]
    #[serial]
    async fn has_edges_batched_spans_chunk_boundary() {
        let (adapter, _temp_dir) = setup_adapter().await;

        const TOTAL: usize = 600;
        for i in 0..TOTAL {
            adapter
                .add_node(&TestNode::new(&format!("s-{i}"), "src", 0))
                .await
                .unwrap();
            adapter
                .add_node(&TestNode::new(&format!("t-{i}"), "tgt", 0))
                .await
                .unwrap();
        }
        for i in (0..TOTAL).step_by(2) {
            adapter
                .add_edge(&format!("s-{i}"), &format!("t-{i}"), "rel", None)
                .await
                .unwrap();
        }

        let candidates: Vec<EdgeData> = (0..TOTAL)
            .map(|i| {
                (
                    format!("s-{i}"),
                    format!("t-{i}"),
                    "rel".to_string(),
                    HashMap::new(),
                )
            })
            .collect();

        let found = adapter.has_edges(&candidates).await.unwrap();
        assert_eq!(found.len(), TOTAL / 2);
        assert!(
            found.iter().all(|e| {
                e.0.strip_prefix("s-")
                    .and_then(|n| n.parse::<usize>().ok())
                    .is_some_and(|n| n % 2 == 0)
            }),
            "only the stored (even-indexed) edges come back"
        );
    }

    /// Ids carrying Cypher metacharacters must survive the inlined `IN` list.
    /// Exercises `cypher_id_list`, which every batched path now shares.
    #[tokio::test]
    #[serial]
    async fn batched_paths_escape_quotes_and_backslashes_in_ids() {
        let (adapter, _temp_dir) = setup_adapter().await;

        let tricky = r"o'brien\path";
        let plain = "n-plain";
        adapter
            .add_node(&TestNode::new(tricky, "Tricky", 1))
            .await
            .unwrap();
        adapter
            .add_node(&TestNode::new(plain, "Plain", 2))
            .await
            .unwrap();
        adapter
            .add_edge(tricky, plain, "o'rel", None)
            .await
            .unwrap();

        // get_nodes: both ids come back through the escaped IN list.
        let nodes = adapter
            .get_nodes(&[tricky.to_string(), plain.to_string()])
            .await
            .unwrap();
        assert_eq!(nodes.len(), 2);

        // has_edges: the escaped triple matches.
        let found = adapter
            .has_edges(&[(tricky.into(), plain.into(), "o'rel".into(), HashMap::new())])
            .await
            .unwrap();
        assert_eq!(found.len(), 1);

        // delete_nodes: the escaped id is removed.
        adapter.delete_nodes(&[tricky.to_string()]).await.unwrap();
        assert!(adapter.get_node(tricky).await.unwrap().is_none());
    }

    #[tokio::test]
    #[serial]
    async fn get_nodes_batched_returns_existing_and_skips_missing() {
        let (adapter, _temp_dir) = setup_adapter().await;

        adapter
            .add_node(&TestNode::new("n-1", "One", 1))
            .await
            .unwrap();
        adapter
            .add_node(&TestNode::new("n-2", "Two", 2))
            .await
            .unwrap();

        let nodes = adapter
            .get_nodes(&["n-1".to_string(), "missing".to_string(), "n-2".to_string()])
            .await
            .unwrap();

        let mut names: Vec<String> = nodes
            .iter()
            .filter_map(|n| n.get("name").and_then(|v| v.as_str()).map(str::to_string))
            .collect();
        names.sort();
        assert_eq!(names, vec!["One".to_string(), "Two".to_string()]);

        assert!(adapter.get_nodes(&[]).await.unwrap().is_empty());
    }

    #[tokio::test]
    #[serial]
    async fn delete_nodes_batched_removes_all_and_detaches_edges() {
        let (adapter, _temp_dir) = setup_adapter().await;

        for id in ["d-1", "d-2", "keep"] {
            adapter.add_node(&TestNode::new(id, id, 0)).await.unwrap();
        }
        adapter.add_edge("d-1", "d-2", "rel", None).await.unwrap();
        adapter.add_edge("d-1", "keep", "rel", None).await.unwrap();

        adapter
            .delete_nodes(&["d-1".to_string(), "d-2".to_string()])
            .await
            .unwrap();

        assert!(adapter.get_node("d-1").await.unwrap().is_none());
        assert!(adapter.get_node("d-2").await.unwrap().is_none());
        assert!(adapter.get_node("keep").await.unwrap().is_some());
        // DETACH DELETE took the incident edges with the nodes.
        assert!(adapter.get_edges("keep").await.unwrap().is_empty());

        // Empty input is a no-op, not an error.
        adapter.delete_nodes(&[]).await.unwrap();
    }

    /// The reason [`LadybugAdapter::read_gate`] exists, pinned.
    ///
    /// lbug's `TransactionManager::checkpoint()` holds
    /// `mtxForSerializingPublicFunctionCalls` while it waits for active
    /// transactions to leave, and a read-only transaction leaves via `commit()`,
    /// which needs that same mutex. A CHECKPOINT started under an in-flight read
    /// therefore cannot succeed: it spins for its full 5 s timeout with every
    /// other query blocked behind the mutex, and then throws. The flush must see
    /// that coming and decline — quickly, and out loud.
    ///
    /// The guard here is the exact one `execute_query` holds for the life of its
    /// transaction, so "a read is in flight" is reproduced rather than simulated.
    #[tokio::test]
    #[serial]
    async fn flush_declines_instead_of_stalling_while_a_read_is_in_flight() {
        let (adapter, _dir) = setup_adapter().await;
        adapter
            .add_node_raw(json!({"id": "n", "name": "N", "type": "T"}))
            .await
            .unwrap();

        // A reader parked on another thread, exactly as a slow query would be.
        let gate = Arc::clone(&adapter.read_gate);
        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let reader = std::thread::spawn(move || {
            let _read_guard = gate.read().unwrap();
            ready_tx.send(()).unwrap();
            let _ = release_rx.recv();
        });
        ready_rx.recv().unwrap();

        let started = std::time::Instant::now();
        let flushed = adapter.flush().await.expect("flush must not be an Err");
        let elapsed = started.elapsed();

        assert!(
            !flushed,
            "a flush that never reached CHECKPOINT must report false, not claim durability"
        );
        // The whole point: bounded by the quiesce budget, not by lbug's 5 s
        // checkpoint timeout. Generous here so a loaded CI box cannot flake it,
        // while still failing loudly if the 5 s stall ever comes back.
        assert!(
            elapsed < std::time::Duration::from_secs(2),
            "a flush under an in-flight read must decline quickly, took {elapsed:?}"
        );

        release_tx.send(()).unwrap();
        reader.join().unwrap();

        // And the next one still happens: a decline is a skip, not a latch.
        assert!(
            adapter.flush().await.expect("flush must not be an Err"),
            "once the reader has left, the flush must go through"
        );
    }

    /// A flush with nothing in its way reports the checkpoint it actually did.
    ///
    /// The half that keeps the honesty from being vacuous: if `flush` simply
    /// always returned `false` the test above would still pass.
    #[tokio::test]
    #[serial]
    async fn flush_reports_true_when_the_checkpoint_runs() {
        let (adapter, _dir) = setup_adapter().await;
        adapter
            .add_node_raw(json!({"id": "n", "name": "N", "type": "T"}))
            .await
            .unwrap();

        assert!(
            adapter.flush().await.expect("flush must not be an Err"),
            "an unobstructed checkpoint must report true"
        );
        // Still serving, which is what separates this from a close.
        assert!(adapter.has_node("n").await.unwrap());
    }

    /// A real read really does take the gate — the wiring, not just the field.
    ///
    /// Without this, `execute_query` could quietly lose its guard and every
    /// assertion above would keep passing while the 5 s stall came back.
    #[tokio::test]
    #[serial]
    async fn a_read_in_progress_holds_the_gate() {
        let (adapter, _dir) = setup_adapter().await;
        assert!(
            adapter.read_gate.try_write().is_ok(),
            "precondition: the gate is free when nothing is reading"
        );

        let gate = Arc::clone(&adapter.read_gate);
        // `execute_query` is synchronous and holds the gate for its whole body,
        // so observe it from another thread while the read is under way.
        let observer = std::thread::spawn(move || {
            let mut seen_held = false;
            for _ in 0..2_000 {
                if matches!(gate.try_write(), Err(TryLockError::WouldBlock)) {
                    seen_held = true;
                    break;
                }
                std::thread::sleep(std::time::Duration::from_micros(50));
            }
            seen_held
        });

        // Enough reads that the observer cannot miss every one of them.
        for _ in 0..2_000 {
            adapter
                .execute_query("MATCH (n:Node) RETURN COUNT(n)")
                .unwrap();
        }

        assert!(
            observer.join().unwrap(),
            "execute_query must hold read_gate for the life of its transaction"
        );
    }

    /// A flush that could not reach the store at all must not report a
    /// checkpoint.
    ///
    /// `db()` returns the same `ConnectionError` for two states that are
    /// nothing alike: closed (where `close` has already checkpointed, so
    /// `Ok(true)` is the truth) and poisoned (where a writer panicked holding
    /// the handle lock and nothing has been checkpointed). Treating the second
    /// as the first is the worse half: one earlier panic disables every
    /// checkpoint for the rest of the process while each flush claims it ran,
    /// and `checkpoint_graph_after` logs "graph checkpointed" the whole time.
    #[tokio::test]
    #[serial]
    async fn a_poisoned_handle_lock_reports_no_checkpoint_rather_than_success() {
        let (adapter, _dir) = setup_adapter().await;
        let adapter = Arc::new(adapter);
        adapter
            .add_node_raw(json!({"id": "n", "name": "N", "type": "T"}))
            .await
            .unwrap();

        // Poison the handle lock exactly as a writer panicking mid-query does.
        // The panic is expected, so keep it out of the test log.
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(|_| {}));
        let poisoner = Arc::clone(&adapter);
        let joined = std::thread::spawn(move || {
            let _guard = poisoner.db.write().unwrap();
            panic!("poisoning the handle lock on purpose");
        })
        .join();
        std::panic::set_hook(previous);
        assert!(
            joined.is_err(),
            "precondition: the poisoning thread panicked"
        );
        assert!(
            adapter.db.read().is_err(),
            "precondition: the handle lock is poisoned"
        );

        assert!(
            !adapter.flush().await.expect("flush must not be an Err"),
            "a flush that never reached the store must report false, not the closed adapter's \
             'already checkpointed' true"
        );
    }

    /// A writer that arrives while `write_lock` is held must not park the
    /// runtime worker it is running on.
    ///
    /// [`LadybugAdapter::flush`] holds `write_lock` for the whole of a
    /// CHECKPOINT — ~1.5 s for a 660 KB WAL, and real stores are larger. While
    /// that lock was a `std::sync::Mutex`, every write path took it *inline on
    /// its async task*, so a cognify writing while the app was backgrounded
    /// parked a tokio worker on `lock()` for that whole window: not a deadlock,
    /// but a worker that can run nothing else — no other task, and on a
    /// current-thread runtime not even the timers.
    ///
    /// A current-thread runtime is exactly one worker, which makes the
    /// difference observable rather than statistical: with a blocking lock the
    /// 50 ms timer below cannot fire until the holder lets go, so `elapsed`
    /// comes out at the full hold.
    #[tokio::test(flavor = "current_thread")]
    #[serial]
    async fn a_writer_waiting_on_the_write_lock_does_not_park_the_runtime_worker() {
        const HOLD: std::time::Duration = std::time::Duration::from_millis(500);

        let (adapter, _dir) = setup_adapter().await;
        let adapter = Arc::new(adapter);

        // Stands in for a flush's checkpoint: the same lock, held the same way,
        // for as long as one would hold it.
        let held = Arc::clone(&adapter.write_lock).lock_owned().await;
        let releaser = tokio::spawn(async move {
            tokio::time::sleep(HOLD).await;
            drop(held);
        });

        let writer = tokio::spawn({
            let adapter = Arc::clone(&adapter);
            async move {
                adapter
                    .add_node_raw(json!({"id": "w", "name": "W", "type": "T"}))
                    .await
            }
        });

        let started = std::time::Instant::now();
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let elapsed = started.elapsed();

        assert!(
            elapsed < HOLD / 2,
            "the runtime kept running while a writer waited for the write lock, so a 50 ms \
             timer must fire in about 50 ms; it took {elapsed:?}, which is the writer \
             blocking this worker for the whole hold"
        );
        assert!(
            !writer.is_finished(),
            "precondition: the writer must still be waiting on the held write lock"
        );

        // And the write still lands once the lock is free — the waiting writer
        // was queued, not dropped.
        releaser.await.unwrap();
        writer.await.unwrap().unwrap();
        assert!(adapter.has_node("w").await.unwrap());
    }

    /// `find_edge_type_points_in_use` reads edges only (SDK-709): a node whose
    /// stored properties are not JSON makes `get_graph_data` (the trait
    /// default's read) fail, but not this override, which never reads a node
    /// payload.
    #[tokio::test]
    #[serial]
    async fn edge_type_points_in_use_reads_no_node_payload() {
        let (adapter, _dir) = setup_adapter().await;
        adapter
            .add_nodes_raw(vec![
                json!({"id": "a", "name": "A", "type": "T"}),
                json!({"id": "b", "name": "B", "type": "T"}),
            ])
            .await
            .unwrap();
        adapter
            .add_edges(&[
                (
                    "a".into(),
                    "b".into(),
                    "knows".into(),
                    HashMap::from([(Cow::Borrowed("edge_text"), json!("A knows B."))]),
                ),
                ("b".into(), "a".into(), "works at".into(), HashMap::new()),
            ])
            .await
            .unwrap();
        adapter
            .execute_query("MATCH (n:Node) WHERE n.id = 'a' SET n.properties = 'not json {'")
            .unwrap();
        assert!(
            adapter.get_graph_data().await.is_err(),
            "precondition: a node payload that is not JSON fails a full-graph read"
        );

        let asked = vec![
            "a knows b.".to_string(),
            "WORKS_AT".to_string(),
            "knows".to_string(),
        ];
        let got = adapter.find_edge_type_points_in_use(&asked).await.unwrap();
        assert_eq!(
            got,
            HashSet::from([
                cognee_models::EdgeType::deterministic_id("a knows b."),
                cognee_models::EdgeType::deterministic_id("works_at"),
            ])
        );
    }
}
