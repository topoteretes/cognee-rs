//! PGVector adapter — stores vectors in PostgreSQL via the `pgvector` extension.
//!
//! Each `(data_type, field_name)` pair maps to a dedicated PostgreSQL table with
//! columns: `id UUID PRIMARY KEY`, `vector vector(N)`, `metadata JSONB`.
//! A `_vector_collections` bookkeeping table tracks which collection tables exist.
//!
//! # Indexing
//!
//! Each collection also carries an HNSW index over its `vector` column, built at
//! [`VectorDB::create_collection`] time with the `vector_cosine_ops` opclass —
//! matching the `<=>` operator every search orders by. Without it, similarity
//! search is an exact sequential scan over the whole collection.
//!
//! Two deliberate exceptions:
//!
//! - Collections wider than pgvector can index are not indexed and keep the
//!   exact scan: [`HALFVEC_INDEX_MAX_DIMENSION`] (4000), or
//!   [`VECTOR_INDEX_MAX_DIMENSION`] (2000) on a pgvector without `halfvec`.
//! - [`VectorDB::search_similar_filtered`] forces the exact scan, because
//!   pgvector post-filters an index scan and that would break the
//!   filter-then-limit guarantee that path exists to provide. See the comment
//!   at that call site.
//!
//! Collections created before indexing existed keep only their btree primary
//! key; [`PgVectorAdapter::create_missing_vector_indexes`] backfills them.

use async_trait::async_trait;
use sea_orm::sea_query::{
    Alias, Asterisk, Expr, Func, Iden, IntoTableRef, OnConflict, Order, PostgresQueryBuilder,
    Query, Table, TableRef,
};
// `sea_orm::ExprTrait` is called by path, not imported: its blanket impl covers
// every `Into<Expr>` type, so importing it makes integer `.max()` ambiguous.
use sea_orm::{
    ConnectOptions, ConnectionTrait, Database, DatabaseBackend, DatabaseConnection, Statement,
    TransactionTrait,
};
use sea_orm_migration::MigratorTrait;
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::sync::RwLock;
use tracing::{Span, debug, instrument, warn};
use uuid::Uuid;

use cognee_utils::sanitize::sanitize_json;
use cognee_utils::tracing_keys::{
    COGNEE_DB_ROW_COUNT, COGNEE_VECTOR_COLLECTION, COGNEE_VECTOR_RESULT_COUNT,
};

use crate::collection_vector_length::CollectionDimensions;
use crate::error::{VectorDBError, VectorDBResult};
use crate::models::{
    SearchResult, VectorPoint, dedup_points_by_id_cow, dedup_points_by_id_last_wins_cow, unique_ids,
};
use crate::vector_db_trait::{VectorDB, VectorIndexBackfill};
use crate::zero_norm::{warn_zero_norm_points, warn_zero_norm_query, warn_zero_norm_query_batch};

#[cfg(test)]
#[path = "pgvector_index_tests.rs"]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code — panics are acceptable failures"
)]
mod vector_index_tests;

#[cfg(test)]
#[path = "pgvector_pinned_schema_tests.rs"]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code — panics are acceptable failures"
)]
mod pinned_schema_tests;

#[cfg(test)]
#[path = "pgvector_collection_length_tests.rs"]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code — panics are acceptable failures"
)]
mod collection_length_tests;

/// Ids per `= ANY($1::uuid[])` array parameter (retrieve, score_by_ids,
/// score_by_ids_batch, delete).
const ID_BATCH: usize = 20_000;

/// Query vectors per `score_by_ids_batch` statement, each its own distance
/// expression and bind parameter: bounds the statement text and keeps the
/// parameters far below PostgreSQL's 65 535 for any batch the callers send
/// (one per sub-question). A larger batch reads its rows once per group.
const SCORE_QUERIES_PER_STATEMENT: usize = 256;

/// Rows per multi-row upsert `INSERT` (three bind parameters per row, so
/// 6 000 parameters — well under PostgreSQL's 65 535). Full batches share one
/// statement text, so their prepared statement is cached per connection.
const WRITE_BATCH: usize = 2000;

/// `ON CONFLICT (id)` metadata for [`VectorDB::index_points`]: the incoming
/// metadata with `dataset_ids` replaced by the union of the stored row's and
/// the incoming point's membership — stored `dataset_ids`, stored
/// `dataset_id`, incoming `dataset_ids`, incoming `dataset_id`; strings only,
/// blanks skipped, first occurrence wins — which is exactly
/// [`VectorPoint::merge_dataset_membership`] applied with the stored row as
/// `previous`. With no membership on either side the incoming metadata is
/// kept as is. Computed server-side, so no read-before-write round trip.
const MERGED_METADATA: &str = "COALESCE((
  SELECT jsonb_set(EXCLUDED.metadata, '{dataset_ids}', jsonb_agg(to_jsonb(d.v) ORDER BY d.o))
  FROM (
    SELECT s.v, min(s.o) AS o FROM (
      SELECT a.e #>> '{}' AS v, a.n AS o
        FROM jsonb_array_elements(CASE WHEN jsonb_typeof(t.metadata->'dataset_ids') = 'array'
                                       THEN t.metadata->'dataset_ids' ELSE '[]'::jsonb END)
             WITH ORDINALITY a(e, n)
       WHERE jsonb_typeof(a.e) = 'string'
      UNION ALL
      SELECT t.metadata->>'dataset_id', 1000000000
       WHERE jsonb_typeof(t.metadata->'dataset_id') = 'string'
      UNION ALL
      SELECT b.e #>> '{}', 2000000000 + b.n
        FROM jsonb_array_elements(CASE WHEN jsonb_typeof(EXCLUDED.metadata->'dataset_ids') = 'array'
                                       THEN EXCLUDED.metadata->'dataset_ids' ELSE '[]'::jsonb END)
             WITH ORDINALITY b(e, n)
       WHERE jsonb_typeof(b.e) = 'string'
      UNION ALL
      SELECT EXCLUDED.metadata->>'dataset_id', 4000000000
       WHERE jsonb_typeof(EXCLUDED.metadata->'dataset_id') = 'string'
    ) s
    WHERE s.v <> ''
    GROUP BY s.v
  ) d
  HAVING count(*) > 0), EXCLUDED.metadata)";

/// HNSW graph degree. Above pgvector's default of 16: with m = 16 /
/// ef_construction = 64 a 209k-row EdgeType index (clustered, low intrinsic
/// dimension) left whole clusters unreachable — recall@100 0.883 with two of
/// 20 queries near 0.02-0.06 at any ef_search <= 200 — and m = 24 /
/// ef_construction = 128 raised it to 0.9985 for ~1.75x the build time at
/// the same index size.
/// Default `m`; `vector.pgvector.hnsw_m` (`COGNEE_PGVECTOR_HNSW_M`) overrides
/// it — see [`PgVectorConfig`].
const HNSW_M: u32 = 24;

/// HNSW build-time candidate list size (pgvector's default is 64); see
/// [`HNSW_M`]. `COGNEE_PGVECTOR_HNSW_EF_CONSTRUCTION` overrides it.
const HNSW_EF_CONSTRUCTION: u32 = 128;

/// Widest collection pgvector can index with the full-precision
/// `vector_cosine_ops` opclass (`column cannot have more than 2000
/// dimensions`). It is this adapter's ceiling only on a pgvector without the
/// `halfvec` type (below [`HALFVEC_MIN_VERSION`]), whose index is the
/// full-precision one; with `halfvec` the ceiling is
/// [`HALFVEC_INDEX_MAX_DIMENSION`]. Read only through
/// [`PgVectorAdapter::is_indexable_dimension`] — see there for why every gate
/// has to make the same decision.
const VECTOR_INDEX_MAX_DIMENSION: usize = 2000;

/// Widest collection this adapter builds an HNSW index for: pgvector's own
/// limit for the `halfvec_cosine_ops` expression index, which is the index
/// every collection gets on a pgvector with `halfvec`. Above it a collection
/// keeps the exact scan and says so, rather than failing `create_collection`
/// outright.
///
/// This used to be 2000, leaving `text-embedding-3-large` (3072-d) on the exact
/// scan on the strength of a 3 000-row benchmark of uniform random vectors,
/// where the index lost (22.5 ms against 15.4-16.0 ms). That benchmark measured
/// the wrong thing twice over. Uniform vectors are HNSW's worst case, and a
/// 3072-d vector (12 kB) cannot be stored in its heap row whatever
/// [`VectorDB::create_collection`] asks for, so it lives in TOAST — which the
/// planner does not cost (see [`INLINE_VECTOR_MAX_DIMENSION`]). At production
/// size the exact scan reads every TOASTed vector on every search: the Rust
/// BYOC 100 MB run measured a hybrid-search median of 8.4 s against ~3 s for
/// the indexed Python store, with probe searches timing out (ENG-33). Measured
/// here on pgvector 0.8.6, 12 000 clustered 3072-d rows (160 MB, 800 kB of it
/// heap), `m = 24 / ef_construction = 128`, top-100 at `hnsw.ef_search = 200`:
///
/// | | exact scan | halfvec HNSW |
/// |---|---|---|
/// | top-100, cold buffers | 96 ms | 7.6 ms |
/// | top-100, warm | 96 ms | 3.2 ms |
/// | recall@100 against the exact scan | — | 100 / 100 |
/// | build | — | 9.8 s (2 workers) |
///
/// and on 3 000 of those rows, 10.2 ms exact against 3.3 ms for the index. The
/// Python SDK indexes the same widths the same way (topoteretes/cognee#6158).
const HALFVEC_INDEX_MAX_DIMENSION: usize = 4000;

/// Widest vector a collection keeps inline in its heap row.
///
/// [`VectorDB::create_collection`] makes the column `STORAGE MAIN` with
/// `toast_tuple_target = 8160`, so a vector stays in the row as long as the row
/// fits in a page: measured with a ~1 kB `metadata`, 2010-d rows kept the whole
/// table in the heap and 2048-d rows left 248 kB of heap for 25 MB of TOAST.
/// Past that, the planner costs a sequential scan by its heap pages alone and
/// sees none of the TOAST reads, so it rates the scan of a 3 000-row 3072-d
/// collection at a quarter of the index scan — and, with the search ordered by
/// the index's `vector::halfvec(n)` expression, picks a scan that then casts
/// every stored vector to fp16: 60 ms, against 10 ms for the exact scan and
/// 3.3 ms for the index it passed over. The planner found the index on its
/// own only from ~9 000 rows. [`PgVectorAdapter::ann_search_locals`] therefore
/// turns the sequential scan off for an approximate search of a collection this
/// wide, as the Python SDK does for the same reason.
///
/// 2000 rounds the measured boundary down. A collection between it and the
/// true boundary pays one transaction per search for a steer it did not need,
/// and no embedding model has that width.
const INLINE_VECTOR_MAX_DIMENSION: usize = 2000;

/// How long a search treats a collection found without its HNSW index (see
/// [`PgVectorAdapter::check_vector_index`]) as indexless before it asks the
/// catalog again. Another process may build the index (`cognee-cli
/// vector-reindex`) or finish the bulk load that dropped it, and this adapter
/// would otherwise keep the exact scan for the rest of its life; one catalog
/// round trip a minute per such collection is the price of noticing.
const UNINDEXED_RECHECK: std::time::Duration = std::time::Duration::from_secs(60);

/// Span field (on the `search` and `batch_search_similar` spans) counting the
/// queries the exact fallback of [`PgVectorAdapter::candidate_select_sql`]
/// answered. pgvector-specific, so it lives here rather than among the
/// Python-parity keys in `cognee_utils::tracing_keys`.
const PGVECTOR_EXACT_FALLBACKS: &str = "cognee.vector.exact_fallbacks";

/// pgvector's own default `hnsw.ef_search`.
///
/// Load-bearing, not decorative: an HNSW index scan returns **at most**
/// `ef_search` tuples and then ends, so a `LIMIT` above it is silently unmet —
/// no error, just fewer rows. cognee's retrieval paths ask for
/// `DEFAULT_WIDE_SEARCH_TOP_K = 100`, so leaving this at 40 would quietly drop
/// 60% of every graph-completion, triplet and temporal seed set.
const HNSW_EF_SEARCH_DEFAULT: usize = 40;

/// Candidate-list size per requested row: an ANN search runs with
/// `hnsw.ef_search = HNSW_EF_PER_K * top_k` (at least pgvector's default,
/// at most [`HNSW_EF_SEARCH_MAX`]). With `ef_search = top_k` a top-100 search
/// missed ~1% of the true top 100 at 10k rows and ~10% on EdgeType at 100k.
const HNSW_EF_PER_K: usize = 2;

/// Session `hnsw.ef_search` on pools this adapter opens itself: covers
/// cognee's `DEFAULT_WIDE_SEARCH_TOP_K = 100` searches (at
/// [`HNSW_EF_PER_K`]) without a per-query `SET LOCAL` transaction.
const HNSW_EF_SEARCH_SESSION: usize = 200;

/// Largest `hnsw.ef_search` pgvector accepts. Beyond this a search cannot be
/// made to return `top_k` rows by raising `ef_search`, so those queries fall
/// back to the exact scan — see [`PgVectorAdapter::ann_search_locals`].
const HNSW_EF_SEARCH_MAX: usize = 1000;

/// `hnsw.iterative_scan`, as a `SET LOCAL`. The value, and why it is
/// `relaxed_order` rather than `strict_order`, are in [`PgVectorAdapter::new`],
/// which sets the same thing as a connection option on its own pool; this is
/// the form [`PgVectorAdapter::untuned_session_locals`] uses on a connection it
/// did not open.
const ITERATIVE_SCAN_LOCAL: &str = "SET LOCAL hnsw.iterative_scan = relaxed_order";

/// `plan_cache_mode`, as a `SET LOCAL` — the twin of [`ITERATIVE_SCAN_LOCAL`].
const PLAN_CACHE_LOCAL: &str = "SET LOCAL plan_cache_mode = force_custom_plan";

/// Keeps an approximate search of an out-of-line collection on its HNSW index;
/// see [`PgVectorAdapter::ann_search_locals`].
const INDEX_STEER_LOCAL: &str = "SET LOCAL enable_seqscan = off";

/// Batches of at least this many points into an HNSW-indexed collection are
/// candidates for [`PgVectorAdapter::upsert_rebuilding_index`].
const HNSW_REBUILD_MIN_ROWS: usize = 200;

/// Rebuild the HNSW index around a batch that would insert at least this
/// fraction of the collection's current rows into it (see
/// [`PgVectorAdapter::upsert_rebuilding_index`]). Calibrated at 100k: four
/// concurrent writers insert at ~0.5 ms per row, a 4-worker build of a 212k
/// index costs ~0.14 ms per row of the whole collection, so a rebuild pays
/// off from roughly 0.3 x the current rows; 0.4 leaves room for re-indexed
/// points that turn out to be no-ops.
const HNSW_REBUILD_RATIO: f64 = 0.4;

/// `max_parallel_maintenance_workers` for an index rebuild (the server default
/// is 2). pgvector's HNSW build scales with workers: 41k 384-d rows took
/// 12.8 s / 5.0 s / 3.2 s / 2.1 s with 0 / 2 / 4 / 7 workers here. Still
/// capped by the server's `max_parallel_workers` / `max_worker_processes`.
const HNSW_BUILD_WORKERS: u32 = 4;

/// Inside a bulk-load scope (see [`VectorDB::begin_bulk_load`]), drop a
/// collection's HNSW index once the points written to it in this scope reach
/// this fraction of its rows, and build it once when the scope ends.
///
/// A ski-rental break-even: a live insert costs ~1.2-1.7 ms per 384-d row
/// (~0.35 ms wall with four writers) and a 7-worker build ~0.09 ms per row of
/// the whole collection (209k rows: 17.9 s), so keep inserting live until
/// the live cost already paid in this scope equals one build — ~0.25 x the
/// rows — then stop maintaining the index. Worst case this costs one build
/// more than staying live; an empty or small collection defers at once.
const BULK_DEFER_RATIO: f64 = 0.25;

/// The answer [`bulk_defer_reached`] gives, which is three-valued because the
/// collection's live row count is not re-read on every batch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BulkDefer {
    /// Keep maintaining the index: below [`BULK_DEFER_RATIO`] whatever the
    /// collection's exact size is.
    No,
    /// Stop maintaining it: at or above [`BULK_DEFER_RATIO`] whatever the
    /// collection's exact size is.
    Yes,
    /// Between the two: the cached count is too old to decide, so the caller
    /// has to issue one `count(*)` and ask again.
    Recount,
}

/// Whether a collection this bulk load has handed `written` points should stop
/// maintaining its HNSW index, given that a `count(*)` returned `live_rows`
/// back when the load had written `counted_at` points to it.
///
/// The rule being decided is the one the per-batch `count(*)` implemented:
/// defer once `written >= BULK_DEFER_RATIO x (the collection's live rows
/// *now*)`. Live rows now is not known, but it is bracketed. Nothing but this
/// load writes to the collection, so it has gained at most the
/// `written - counted_at` points handed over since the count, and — absent a
/// delete, which [`PgVectorAdapter::delete_points`] invalidates the count for —
/// it has lost none:
///
/// ```text
/// live_rows  <=  live rows now  <=  live_rows + (written - counted_at)
/// ```
///
/// So the threshold against the upper bound is reached => it is reached
/// against the true count ([`BulkDefer::Yes`]); the threshold against the
/// lower bound is not reached => it is not reached against the true count
/// ([`BulkDefer::No`]). Only between those is a fresh count needed, and a
/// fresh count collapses the bracket (`counted_at == written`), so asking
/// again after one always answers `Yes` or `No`.
///
/// The band that needs a count is `[0.25 x base, base / 3)` wide in `written`,
/// entered at most once per load per collection and left for good at
/// `base / 3` — which is why this costs a handful of counts over a load rather
/// than one per batch. An all-new (append) load walks that band and ends up
/// deferring at `base / 3`; an all-overwrite load defers at `0.25 x base`,
/// because its live count never grows. Estimating the size as
/// `base + written` instead collapses both to `base / 3` and pushes an extra
/// `base / 12` rows of an overwriting load through a live index.
///
/// An empty collection (`live_rows == 0`, freshly counted) defers on its first
/// batch, which is the intended behaviour — there is no index work worth
/// maintaining.
fn bulk_defer_reached(written: i64, live_rows: i64, counted_at: i64) -> BulkDefer {
    let written = written.max(0);
    if written == 0 {
        // Nothing written is not a load at all.
        return BulkDefer::No;
    }
    let low = live_rows.max(0);
    let since = written.saturating_sub(counted_at.max(0)).max(0);
    let high = low.saturating_add(since);
    if (written as f64) >= BULK_DEFER_RATIO * high as f64 {
        return BulkDefer::Yes;
    }
    if (written as f64) < BULK_DEFER_RATIO * low as f64 {
        return BulkDefer::No;
    }
    BulkDefer::Recount
}

/// `max_parallel_maintenance_workers` for the end-of-load build (the server
/// caps it by `max_parallel_workers` / `max_worker_processes`, 8 by default).
const BULK_BUILD_WORKERS: u32 = 7;

/// Concurrent upsert statements for a batch that goes into a live HNSW
/// index (see [`PgVectorAdapter::write_points_concurrently`]).
const HNSW_INSERT_WRITERS: usize = 4;

/// Smallest per-statement batch when a load is split across writers.
const HNSW_INSERT_MIN_BATCH: usize = 250;

/// Lower / upper bound of the `maintenance_work_mem` (kB) an index rebuild
/// runs under: pgvector's default, and 2 GB. The upper bound is what
/// `vector.pgvector.maintenance_work_mem_mb`
/// (`COGNEE_PGVECTOR_MAINTENANCE_WORK_MEM_MB`) overrides (see
/// [`PgVectorConfig`]).
const HNSW_BUILD_BUDGET_MIN_KB: i64 = 64 * 1024;
const HNSW_BUILD_BUDGET_MAX_KB: i64 = 2 * 1024 * 1024;

cognee_config_core::config_section! {
    /// Operator overrides for the pgvector index-build knobs above. Registered
    /// by the pgvector factory, so these settings exist only in builds with the
    /// `pgvector` feature.
    ///
    /// They exist because the defaults are calibrated on one machine against
    /// one corpus shape, and the two that cost resources — parallel
    /// maintenance workers and `maintenance_work_mem` — have to be turnable
    /// *down* on a small or shared server. Each value is clamped to a range the
    /// adapter can still work in (see [`PgVectorTuning`]).
    ///
    /// `hnsw_m` / `hnsw_ef_construction` apply to indexes **built after** the
    /// change; an index already on disk keeps the parameters it was built with
    /// until it is rebuilt (`create_missing_vector_indexes` does not rebuild a
    /// valid index).
    ///
    /// Asking for more parallel maintenance workers than the server can start
    /// is not an error: `max_parallel_maintenance_workers` is a plain
    /// per-session GUC, and Postgres silently launches as many as
    /// `max_parallel_workers` / `max_worker_processes` still allow — down to
    /// zero, where the build runs serially.
    pub struct PgVectorConfig in "vector.pgvector" {
        /// `m` of every HNSW index built from now on (2–100).
        pub hnsw_m: u64 = u64::from(HNSW_M) => {
            env: ["COGNEE_PGVECTOR_HNSW_M"], alias: ["pgvector_hnsw_m"], secret: false,
        },
        /// `ef_construction` of those builds (`2 * m`–1000).
        pub hnsw_ef_construction: u64 = u64::from(HNSW_EF_CONSTRUCTION) => {
            env: ["COGNEE_PGVECTOR_HNSW_EF_CONSTRUCTION"], alias: ["pgvector_hnsw_ef_construction"], secret: false,
        },
        /// `max_parallel_maintenance_workers` for every build (0–64); unset uses
        /// 4 for a rebuild and 7 for a bulk load.
        pub maintenance_workers: Option<u64> = None => {
            env: ["COGNEE_PGVECTOR_MAINTENANCE_WORKERS"], alias: ["pgvector_maintenance_workers"], secret: false,
        },
        /// Ceiling of the per-build `maintenance_work_mem`, in MB (64–65536).
        pub maintenance_work_mem_mb: u64 = (HNSW_BUILD_BUDGET_MAX_KB / 1024) as u64 => {
            env: ["COGNEE_PGVECTOR_MAINTENANCE_WORK_MEM_MB"], alias: ["pgvector_maintenance_work_mem_mb"], secret: false,
        },
    }
}

/// The index-build tuning an adapter applies: [`PgVectorConfig`] clamped to
/// ranges the adapter can still work in. A value out of range is a typo in a
/// deployment, not something to fail a connection over, so it clamps rather
/// than errors.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PgVectorTuning {
    hnsw_m: u32,
    hnsw_ef_construction: u32,
    maintenance_workers: Option<u32>,
    build_budget_max_kb: i64,
}

impl PgVectorTuning {
    /// Clamp `config`: `m` to 2–100; `ef_construction` to `2 * m`–1000
    /// (pgvector requires `ef_construction >= 2 * m`, so the floor follows `m`
    /// and every `CREATE INDEX` stays valid); workers to at most 64; the
    /// memory ceiling to 64–65536 MB.
    ///
    /// The fields are `u64` (not the `u32` the adapter applies) so a value
    /// past `u32::MAX` still clamps to the ceiling instead of failing to parse
    /// and silently falling back to the default.
    pub fn from_config(config: &PgVectorConfig) -> Self {
        let clamp_u32 = |v: u64, min: u32, max: u32| {
            // In range after the clamp, so the fallback is unreachable.
            u32::try_from(v.clamp(u64::from(min), u64::from(max))).unwrap_or(max)
        };
        let hnsw_m = clamp_u32(config.hnsw_m, 2, 100);
        let floor = hnsw_m * 2;
        Self {
            hnsw_m,
            hnsw_ef_construction: clamp_u32(config.hnsw_ef_construction, floor, 1000.max(floor)),
            maintenance_workers: config.maintenance_workers.map(|w| clamp_u32(w, 0, 64)),
            build_budget_max_kb: i64::from(clamp_u32(
                config.maintenance_work_mem_mb,
                64,
                64 * 1024,
            )) * 1024,
        }
    }

    /// `max_parallel_maintenance_workers` for a build whose measured default is
    /// `default` ([`HNSW_BUILD_WORKERS`] for a mid-load rebuild,
    /// [`BULK_BUILD_WORKERS`] for the one build at the end of a bulk-load
    /// scope); the configured value, when set, replaces both.
    fn maintenance_workers(&self, default: u32) -> u32 {
        self.maintenance_workers.unwrap_or(default)
    }
}

impl Default for PgVectorTuning {
    fn default() -> Self {
        Self::from_config(&PgVectorConfig::default())
    }
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code — panics are acceptable failures"
)]
mod tuning_tests {
    use super::{PgVectorConfig, PgVectorTuning};

    /// Out-of-range values clamp rather than propagate into DDL.
    #[test]
    fn out_of_range_values_clamp() {
        let tuning = |m: u64, ef: u64, workers: Option<u64>, mem: u64| {
            PgVectorTuning::from_config(&PgVectorConfig {
                hnsw_m: m,
                hnsw_ef_construction: ef,
                maintenance_workers: workers,
                maintenance_work_mem_mb: mem,
            })
        };
        assert_eq!(tuning(1, 128, None, 2048).hnsw_m, 2);
        assert_eq!(tuning(100_000, 128, None, 2048).hnsw_m, 100);
        // ef_construction's floor follows m.
        assert_eq!(tuning(48, 10, None, 2048).hnsw_ef_construction, 96);
        assert_eq!(tuning(24, 5000, None, 2048).hnsw_ef_construction, 1000);
        assert_eq!(tuning(24, 128, Some(500), 2048).maintenance_workers(4), 64);
        assert_eq!(tuning(24, 128, None, 2048).maintenance_workers(4), 4);
        assert_eq!(tuning(24, 128, None, 1).build_budget_max_kb, 64 * 1024);
    }

    /// Env values parse like the pre-section `env_u64` did: surrounding
    /// whitespace is ignored, and a value past `u32::MAX` clamps to the
    /// ceiling rather than being dropped in favour of the default.
    #[test]
    fn env_values_trim_and_clamp_past_u32() {
        use cognee_config_core::{ConfigSchema, ConfigSection, ConfigValues, MapEnv};
        let mut schema = ConfigSchema::new();
        schema
            .add(PgVectorConfig::schema())
            .expect("a single section never collides");
        let from_env = |pairs: &[(&str, &str)]| {
            let env: MapEnv = pairs.iter().copied().collect();
            let mut values = ConfigValues::new();
            schema.overlay_env(&mut values, &env);
            PgVectorTuning::from_config(&PgVectorConfig::from_values(&values))
        };
        assert_eq!(from_env(&[("COGNEE_PGVECTOR_HNSW_M", " 48 ")]).hnsw_m, 48);
        let huge = from_env(&[
            ("COGNEE_PGVECTOR_HNSW_M", "5000000000"),
            ("COGNEE_PGVECTOR_MAINTENANCE_WORK_MEM_MB", "5000000000"),
        ]);
        assert_eq!(huge.hnsw_m, 100);
        assert_eq!(huge.build_budget_max_kb, 64 * 1024 * 1024);
    }

    /// The defaults are the measured constants.
    #[test]
    fn defaults_are_the_measured_constants() {
        let t = PgVectorTuning::default();
        assert_eq!(t.hnsw_m, super::HNSW_M);
        assert_eq!(t.hnsw_ef_construction, super::HNSW_EF_CONSTRUCTION);
        assert_eq!(t.maintenance_workers, None);
        assert_eq!(t.build_budget_max_kb, super::HNSW_BUILD_BUDGET_MAX_KB);
    }
}

/// See `migrator::CreateSetNamesFunction`.
const SET_NAMES_FUNCTION_DDL: &str = "
CREATE OR REPLACE FUNCTION cognee_vector_set_names(m jsonb) RETURNS text[]
LANGUAGE sql IMMUTABLE PARALLEL SAFE STRICT AS $fn$
  SELECT COALESCE(array_agg(n), '{}'::text[]) FROM (
    SELECT CASE jsonb_typeof(e)
             WHEN 'string' THEN e #>> '{}'
             WHEN 'object' THEN CASE WHEN jsonb_typeof(e->'name') = 'string' THEN e->>'name' END
           END AS n
    FROM jsonb_array_elements(
      CASE WHEN jsonb_typeof(m->'belongs_to_set') = 'array'
           THEN m->'belongs_to_set' ELSE '[]'::jsonb END) e
  ) s WHERE n IS NOT NULL
$fn$";

/// Postgres truncates any identifier past this many bytes (`NAMEDATALEN - 1`).
const PG_MAX_IDENTIFIER_BYTES: usize = 63;

/// Index-name suffixes. Each is kept whole by [`PgVectorAdapter::index_name`],
/// so two *kinds* of index on one collection can never truncate onto the same
/// name however long the collection name is.
const HNSW_HALFVEC_SUFFIX: &str = "_halfvec_hnsw";
const HNSW_VECTOR_SUFFIX: &str = "_vector_hnsw";
const SET_NAMES_SUFFIX: &str = "_set_names";

/// Leading `ORDER BY` key of the exact fallback in
/// [`PgVectorAdapter::candidate_select_sql`]: `{NAN_LAST}, distance` sorts
/// real distances, then `NaN`, then `NULL`.
///
/// A `NaN` distance is not hypothetical: it is what `vector <=> $1` gives for
/// a stored vector of norm zero — the case [`warn_zero_norm_points`] exists
/// to warn about. Postgres sorts `NaN` as greater than every other `float8`
/// (and equal to itself, which is why `= 'NaN'` is the test), so under the
/// ascending distance order every search returns (lower = closer, the
/// `VectorDB` contract) `NaN` already sorts last on its own, and the outer
/// re-sorts need no extra key. The fallback keeps this one for a second
/// reason: its ordering must not be one an HNSW index can serve, and an
/// ordering that *leads* with a boolean is not, whatever the session
/// settings — so the fallback is exact by construction.
///
/// Sorting booleans ascending puts `false` (every real distance) before `true`.
const NAN_LAST: &str = "(distance = 'NaN'::float8)";

/// Lowest `vector` extension version that has the `halfvec` type and the
/// `halfvec_cosine_ops` opclass (pgvector 0.7.0, May 2024).
///
/// Below it the half-precision index and the `vector::halfvec(n)` ordering both
/// fail outright with `type "halfvec" does not exist` — not a slow fallback, an
/// error on every similarity search — and nothing in the setup would catch it:
/// the migration only runs `CREATE EXTENSION IF NOT EXISTS vector`, which is a
/// no-op against a database that already carries 0.5.x or 0.6.x. So the version
/// is probed once per adapter and the full-precision path used below it; see
/// [`halfvec_in_extversion`] and [`probe_pgvector_features`].
const HALFVEC_MIN_VERSION: (u32, u32) = (0, 7);

/// Lowest `vector` extension version that has the `hnsw.iterative_scan` setting
/// (pgvector 0.8.0, October 2024).
///
/// This one has to be gated, not just preferred. pgvector marks the `hnsw.` GUC
/// prefix reserved, so on an older extension `SET LOCAL hnsw.iterative_scan` is
/// not quietly ignored — it is `unrecognized configuration parameter`, which
/// aborts the transaction and so fails the search that was about to run in it.
/// [`PgVectorAdapter::new`] is not exposed to that, because a libpq connection
/// *option* is applied before any extension library is loaded and therefore
/// becomes a placeholder (dropped with a warning when an older pgvector reserves
/// the prefix); a `SET LOCAL` on a connection that has already touched a vector
/// column is not so lucky. See [`PgVectorAdapter::untuned_session_locals`].
const ITERATIVE_SCAN_MIN_VERSION: (u32, u32) = (0, 8);

/// Whether `extversion` (the `pg_extension.extversion` string of the `vector`
/// extension, e.g. `"0.8.2"`) is at least `min`.
///
/// Only the first two components are compared: both gated features arrived in a
/// `.0`, so no patch release is on a boundary. An unparseable version answers
/// `false`, because each fallback is correct on every version while the gated
/// path is correct on none below its minimum — the safe side of a guess is the
/// slower index, not a store whose every search errors.
fn extversion_at_least(extversion: &str, min: (u32, u32)) -> bool {
    let mut parts = extversion.trim().split('.');
    let (Some(major), Some(minor)) = (parts.next(), parts.next()) else {
        return false;
    };
    // A suffix like `0.8.0-dev` or `0.7` is fine: only the leading digits of
    // each of the first two components are read.
    let num = |s: &str| {
        s.chars()
            .take_while(char::is_ascii_digit)
            .collect::<String>()
            .parse::<u32>()
            .ok()
    };
    match (num(major), num(minor)) {
        (Some(major), Some(minor)) => (major, minor) >= min,
        _ => false,
    }
}

/// [`extversion_at_least`] at [`HALFVEC_MIN_VERSION`].
fn halfvec_in_extversion(extversion: &str) -> bool {
    extversion_at_least(extversion, HALFVEC_MIN_VERSION)
}

/// [`extversion_at_least`] at [`ITERATIVE_SCAN_MIN_VERSION`].
fn iterative_scan_in_extversion(extversion: &str) -> bool {
    extversion_at_least(extversion, ITERATIVE_SCAN_MIN_VERSION)
}

/// What the installed `vector` extension's version allows, probed once per
/// adapter (see [`probe_pgvector_features`]).
#[derive(Debug, Clone, Copy, Default)]
struct PgVectorFeatures {
    /// The `halfvec` type and `halfvec_cosine_ops` opclass
    /// ([`HALFVEC_MIN_VERSION`]).
    halfvec: bool,
    /// The `hnsw.iterative_scan` setting ([`ITERATIVE_SCAN_MIN_VERSION`]).
    iterative_scan: bool,
}

/// Probe the installed `vector` extension once and say which version-gated
/// features this adapter may use.
///
/// Called from both constructors, after the migration has run
/// `CREATE EXTENSION IF NOT EXISTS vector`, so the row is expected to be there.
/// A missing row or a failed query answers "neither" and logs: the adapter stays
/// usable on the full-precision, non-iterative path either way, and degrading
/// loudly beats erroring on every search.
async fn probe_pgvector_features(db: &DatabaseConnection) -> PgVectorFeatures {
    let row = db
        .query_one_raw(Statement::from_string(
            DatabaseBackend::Postgres,
            "SELECT extversion FROM pg_extension WHERE extname = 'vector'",
        ))
        .await;
    let extversion = match row {
        Ok(Some(row)) => row.try_get::<String>("", "extversion").ok(),
        Ok(None) => None,
        Err(e) => {
            warn!(
                error = %e,
                "could not read the installed pgvector version — using the \
                 full-precision HNSW index and ordering"
            );
            return PgVectorFeatures::default();
        }
    };
    let Some(v) = extversion else {
        warn!(
            "the `vector` extension reported no version — using the \
             full-precision HNSW index and ordering"
        );
        return PgVectorFeatures::default();
    };
    if halfvec_in_extversion(&v) {
        debug!("pgvector {v}: using the half-precision HNSW index and ordering");
    } else {
        warn!(
            "pgvector {v} is older than {}.{} and has no `halfvec` type: falling back \
             to the full-precision index and ordering (larger index, slower scans, \
             identical results). `ALTER EXTENSION vector UPDATE` after installing a \
             newer pgvector binary, then `cognee-cli vector-reindex`, switches to the \
             half-precision index.",
            HALFVEC_MIN_VERSION.0, HALFVEC_MIN_VERSION.1,
        );
    }
    if !iterative_scan_in_extversion(&v) {
        // Only `from_connection` adapters can notice: `new`'s pools get this as
        // a connection option, which an older pgvector turns into a dropped
        // placeholder rather than an error.
        debug!(
            "pgvector {v} is older than {}.{} and has no `hnsw.iterative_scan`: a search \
             on a caller-owned connection may return fewer than top_k rows once the \
             collection has dead tuples",
            ITERATIVE_SCAN_MIN_VERSION.0, ITERATIVE_SCAN_MIN_VERSION.1,
        );
    }
    PgVectorFeatures {
        halfvec: halfvec_in_extversion(&v),
        iterative_scan: iterative_scan_in_extversion(&v),
    }
}

/// Cases for the pgvector version gate.
///
/// `cfg(test)` alone, with no feature and no database: what has to be pinned is
/// the *decision*, and that is a pure function of the `extversion` string.
///
/// # Verifying the degraded path against a real old extension
/// Not done here, and not claimed: there is no pgvector 0.6 to hand, and the
/// floating `pgvector/pgvector:pg16` tag CI uses resolves to 0.8.x, which is
/// exactly why this defect reached review. To check it end to end:
///
/// ```text
/// docker run -e POSTGRES_PASSWORD=pg -p 5432:5432 pgvector/pgvector:0.6.2-pg16
/// PGVECTOR_TEST_URL=postgres://postgres:pg@localhost/postgres \
///   cargo test -p cognee-vector --features pgvector -- --test-threads 1
/// ```
///
/// Expected: the `pgvector 0.6.2 is older than 0.7` warning once per adapter,
/// `<coll>_vector_hnsw` instead of `<coll>_halfvec_hnsw` (the index-name
/// assertions in `pgvector_index_tests` are written for the modern name and
/// will fail on that image — they pin the 0.7+ shape deliberately), and every
/// similarity search returning the same rows it does on 0.8.
#[cfg(test)]
mod halfvec_gate_tests {
    use super::halfvec_in_extversion;

    /// 0.7.0 is the boundary, and an unreadable version must land on the
    /// full-precision side — the one that works on every version. Getting the
    /// `false` direction wrong makes every similarity search fail with
    /// `type "halfvec" does not exist`; getting `true` wrong only costs index
    /// size and scan time.
    #[test]
    fn the_gate_opens_at_0_7_and_closes_on_anything_unreadable() {
        for (raw, want) in [
            ("0.8.2", true),
            ("0.7.0", true),
            ("0.7", true),
            (" 0.8.0 ", true),
            ("0.8.0-dev", true),
            ("1.0.0", true),
            ("0.10.0", true),
            ("0.6.2", false),
            ("0.6", false),
            ("0.5.1", false),
            ("", false),
            ("0", false),
            ("unknown", false),
            ("0.x", false),
        ] {
            assert_eq!(
                halfvec_in_extversion(raw),
                want,
                "pgvector {raw:?} must resolve to halfvec = {want}"
            );
        }
    }
}

/// Cases for index naming at the identifier-length limit.
///
/// No feature and no database: the names are pure functions of the collection
/// name, and what has to hold is that the two *kinds* of index on one
/// collection never land on the same name. They used to, silently: a 62-byte
/// collection gave both `coll + "_"`, a 63-byte one gave both the table's own
/// name, and `CREATE INDEX IF NOT EXISTS` reports a taken name as a NOTICE
/// rather than an error.
#[cfg(test)]
mod index_name_tests {
    use super::{
        HNSW_HALFVEC_SUFFIX, HNSW_VECTOR_SUFFIX, PG_MAX_IDENTIFIER_BYTES, PgVectorAdapter,
        SET_NAMES_SUFFIX,
    };

    #[test]
    fn the_index_kinds_never_collide_however_long_the_collection_name_is() {
        // Short names are unaffected; the lengths that used to collide are 62
        // and 63, and the suffix starts being trimmed around 50.
        for len in [1, 10, 49, 50, 51, 57, 61, 62, 63, 64, 200] {
            let coll = "c".repeat(len);
            let hnsw = PgVectorAdapter::vector_index_name(&coll, true);
            let legacy = PgVectorAdapter::vector_index_name(&coll, false);
            let gin = PgVectorAdapter::set_names_index_name(&coll);

            for (what, name, suffix) in [
                ("halfvec hnsw", &hnsw, HNSW_HALFVEC_SUFFIX),
                ("full-precision hnsw", &legacy, HNSW_VECTOR_SUFFIX),
                ("set-names gin", &gin, SET_NAMES_SUFFIX),
            ] {
                assert!(
                    name.len() <= PG_MAX_IDENTIFIER_BYTES,
                    "{what} at collection length {len} must fit the identifier \
                     limit, or Postgres truncates it and `vector_index_state` \
                     looks for a name that was never created: {name}"
                );
                assert!(
                    name.ends_with(suffix),
                    "{what} at collection length {len} must keep its whole \
                     suffix — that is what makes a collision impossible: {name}"
                );
            }

            assert_ne!(
                hnsw, gin,
                "the HNSW and GIN indexes of one {len}-byte collection must \
                 have different names, or the second CREATE INDEX IF NOT \
                 EXISTS silently no-ops against the first"
            );
            assert_ne!(legacy, gin, "and so must the full-precision HNSW index");
            assert_ne!(
                hnsw, coll,
                "an index must never be named after its own table, or \
                 CREATE INDEX IF NOT EXISTS no-ops for ever"
            );
            assert_ne!(gin, coll);
        }
    }
}

/// Cases for the bulk-load deferral threshold.
///
/// No feature and no database: the decision is a pure function of the points
/// written so far and the last `count(*)` of the collection, and the whole
/// point of the change is that it answers what a per-batch `count(*)` would
/// have answered.
#[cfg(test)]
mod bulk_defer_tests {
    use super::{BulkDefer, bulk_defer_reached};

    /// With a count taken *now* (`counted_at == written`) the bracket is a
    /// point, so the answer is the per-batch `count(*)` rule verbatim:
    /// `written >= 0.25 x live rows`. `Recount` is unreachable here.
    #[test]
    fn a_fresh_count_reproduces_the_per_batch_rule() {
        // An empty collection has no index work worth maintaining.
        assert_eq!(bulk_defer_reached(1, 0, 1), BulkDefer::Yes);
        // But nothing written is not a load at all.
        assert_eq!(bulk_defer_reached(0, 0, 0), BulkDefer::No);
        assert_eq!(bulk_defer_reached(0, 300_000, 0), BulkDefer::No);

        // 300k live rows: a quarter of them is the line. The batch below it
        // must not defer, the one on it must.
        assert_eq!(bulk_defer_reached(74_999, 300_000, 74_999), BulkDefer::No);
        assert_eq!(bulk_defer_reached(75_000, 300_000, 75_000), BulkDefer::Yes);

        // The incremental re-cognify the cached count exists for: small
        // batches into a large collection stay under the line.
        assert_eq!(bulk_defer_reached(500, 300_000, 500), BulkDefer::No);

        // Negative or absurd inputs must not panic or wrap.
        assert_eq!(bulk_defer_reached(-1, 300_000, 0), BulkDefer::No);
        assert_eq!(
            bulk_defer_reached(i64::MAX, i64::MAX, i64::MAX),
            BulkDefer::Yes
        );
        assert_eq!(bulk_defer_reached(10, 300_000, -5), BulkDefer::No);
    }

    /// A stale count brackets the live size rather than guessing it: below
    /// `0.25 x` the lower bound is `No`, at or above `0.25 x` the upper bound
    /// is `Yes`, and the band between them is the only place a count is
    /// issued. The band is bounded — it starts at `0.25 x base` and ends at
    /// `base / 3` — so a load pays a handful of counts, not one per batch.
    #[test]
    fn a_stale_count_only_forces_a_recount_inside_the_band() {
        // Counted 300_000 at the start of the load (counted_at = 0).
        assert_eq!(bulk_defer_reached(1, 300_000, 0), BulkDefer::No);
        assert_eq!(bulk_defer_reached(74_999, 300_000, 0), BulkDefer::No);
        // 0.25 x 300_000 <= written < 300_000 / 3: cannot be decided from a
        // count this old, because it depends on how many of those writes were
        // new rows.
        assert_eq!(bulk_defer_reached(75_000, 300_000, 0), BulkDefer::Recount);
        assert_eq!(bulk_defer_reached(99_999, 300_000, 0), BulkDefer::Recount);
        // At base / 3 even a collection that grew by every point written is
        // over the line, so no count can change the answer.
        assert_eq!(bulk_defer_reached(100_000, 300_000, 0), BulkDefer::Yes);
    }

    /// The regression this threshold was changed back for: an append load and
    /// an overwrite load over the same starting collection must not defer at
    /// the same point, because their live row counts diverge.
    ///
    /// Estimating the size as `base + written` made both defer at `base / 3`.
    /// For the overwrite load that is `base / 12` rows too late — 22k rows of
    /// a 261k collection pushed through a live HNSW index at ~1.2 ms each.
    #[test]
    fn an_append_load_and_an_overwrite_load_defer_at_different_points() {
        const BASE: i64 = 300_000;

        // Append: every point written is a new row, so a count taken at
        // `written` returns `BASE + written`...
        let append = |written: i64| bulk_defer_reached(written, BASE + written, written);
        assert_eq!(append(99_999), BulkDefer::No);
        assert_eq!(append(100_000), BulkDefer::Yes); // base / 3

        // ...while an overwrite load's count stays at BASE throughout.
        let overwrite = |written: i64| bulk_defer_reached(written, BASE, written);
        assert_eq!(overwrite(74_999), BulkDefer::No);
        assert_eq!(overwrite(75_000), BulkDefer::Yes); // 0.25 x base
        // Which is where the append load is still maintaining its index.
        assert_eq!(append(75_000), BulkDefer::No);
    }

    /// The bracket has to converge: following the `Recount` answers the way
    /// [`super::PgVectorAdapter::upsert_points`] does must reach a decision,
    /// and must reach it after a number of counts that does not scale with the
    /// number of batches. An append load is the worst case — it is the one
    /// whose live count keeps moving.
    /// The count runs *before* the deciding batch reaches the table, so it is
    /// remembered against `written - incoming`. Recording it against `written`
    /// instead leaves the upper bound one batch short, and a later, smaller
    /// batch is then told to defer before the per-batch `count(*)` rule says
    /// so — the arithmetic below is that case.
    #[test]
    fn a_count_remembered_a_batch_behind_does_not_defer_a_smaller_batch_early() {
        const BASE: i64 = 300_000;

        // Batch 1, 70k all-new points: counted before it lands, so the count
        // is BASE and belongs to `written - 70_000 == 0`.
        assert_eq!(bulk_defer_reached(70_000, BASE, 70_000), BulkDefer::No);

        // Batch 2, 10k points. The collection is now BASE + 70_000, so the
        // rule needs 0.25 x 370_000 = 92_500 and 80_000 must not defer.
        assert_eq!(
            bulk_defer_reached(80_000, BASE, 0),
            BulkDefer::Recount,
            "the bracket spans the threshold, so it must ask rather than guess"
        );
        assert_eq!(
            bulk_defer_reached(80_000, BASE + 70_000, 80_000),
            BulkDefer::No,
            "and the fresh count agrees with the per-batch rule"
        );

        // Remembered against `written`, the upper bound would be 310_000 and
        // 80_000 >= 77_500 would have deferred 12_500 points early.
        assert_eq!(bulk_defer_reached(80_000, BASE, 70_000), BulkDefer::Yes);
    }

    #[test]
    fn following_the_recounts_of_an_append_load_terminates_quickly() {
        const BASE: i64 = 300_000;
        // Last count: `rows` taken when the load had written `at` points.
        let (mut rows, mut at) = (BASE, 0_i64);
        let mut counts = 0;
        let mut written = 0_i64;
        // One batch per 1_000 points, as a cognify run writes them.
        loop {
            written += 1_000;
            assert!(written <= BASE, "must defer long before rewriting the base");
            match bulk_defer_reached(written, rows, at) {
                BulkDefer::Yes => break,
                BulkDefer::No => continue,
                BulkDefer::Recount => {
                    counts += 1;
                    // The count runs before this batch is written, so it sees
                    // BASE + the batches before it, and is remembered against
                    // that total — one batch behind `written`.
                    rows = BASE + written - 1_000;
                    at = written - 1_000;
                    // Deciding now uses the exact live count, not the bound.
                    assert_eq!(
                        bulk_defer_reached(written, rows, written),
                        if written >= BASE / 3 {
                            BulkDefer::Yes
                        } else {
                            BulkDefer::No
                        },
                        "a fresh count must always decide"
                    );
                    if written >= BASE / 3 {
                        break;
                    }
                }
            }
        }
        assert_eq!(written, 100_000, "an append load defers at base / 3");
        assert!(
            (1..=8).contains(&counts),
            "the bracket must converge in a handful of counts, not one per \
             batch (300 batches here); got {counts}"
        );
    }
}

/// Cases for which searches may select candidates in half precision.
///
/// No feature and no database: the decision is a pure function of the
/// dimension, the `top_k`, whether `halfvec` exists at all and whether this
/// collection's index is dropped right now. What it protects
/// is the two paths this adapter and `docs/tools/backends.md` both declare
/// *exact*, where an fp16 ordering would reorder rows at the `LIMIT` boundary
/// and the outer `ORDER BY distance` would not notice — it only re-sorts a
/// candidate set already chosen.
#[cfg(test)]
mod candidate_order_tests {
    use super::{
        HALFVEC_INDEX_MAX_DIMENSION, HNSW_EF_SEARCH_MAX, PgVectorAdapter,
        VECTOR_INDEX_MAX_DIMENSION,
    };

    fn is_fp16(dim: usize, top_k: usize, halfvec: bool) -> bool {
        indexed_is_fp16(dim, top_k, halfvec, false)
    }

    fn indexed_is_fp16(dim: usize, top_k: usize, halfvec: bool, indexless: bool) -> bool {
        PgVectorAdapter::candidate_order_expr("$1", dim, top_k, halfvec, indexless)
            .contains("halfvec")
    }

    #[test]
    fn half_precision_selection_is_confined_to_the_indexable_searches() {
        // The ordinary case, and the two boundaries that still have an index.
        assert!(is_fp16(384, 100, true), "the indexed path selects in fp16");
        assert!(
            is_fp16(HALFVEC_INDEX_MAX_DIMENSION, 100, true),
            "the widest indexable collection is still indexed"
        );
        assert!(
            is_fp16(3072, 100, true),
            "text-embedding-3-large is indexed, so it selects in fp16 (ENG-33)"
        );
        assert!(
            is_fp16(384, HNSW_EF_SEARCH_MAX, true),
            "the largest top_k an ef_search can cover still uses the index"
        );

        // Past the index ceiling pgvector cannot index the collection at all,
        // so the search is the sequential scan the docs call exact.
        assert!(
            !is_fp16(HALFVEC_INDEX_MAX_DIMENSION + 1, 100, true),
            "a collection over the index ceiling must be ordered exactly"
        );

        // Past HNSW_EF_SEARCH_MAX, `ann_search_locals` forces the exact scan
        // precisely to guarantee the true top-k; fp16 would spoil it.
        assert!(
            !is_fp16(384, HNSW_EF_SEARCH_MAX + 1, true),
            "a top_k that forces the exact scan must be ordered exactly"
        );

        // And without the type there is no fp16 expression to emit.
        assert!(!is_fp16(384, 100, false));
    }

    /// The index ceiling is one decision, read through one predicate.
    ///
    /// `is_indexable_dimension` is what index creation, the bulk-load branches
    /// of `upsert_points` and the ordering below all call, so they cannot
    /// disagree by construction — this pins the boundary itself, and that the
    /// ordering really does follow the predicate rather than a second copy of
    /// the constant. The failure it rules out is the one that changes results
    /// rather than latency: a collection ordered in fp16 for an index that was
    /// never built.
    #[test]
    fn the_index_ceiling_is_a_single_shared_decision() {
        // 3072 is `text-embedding-3-large`, the width ENG-33 is about; 4000 is
        // pgvector's own ceiling for the halfvec index.
        for dim in [
            1,
            384,
            1536,
            VECTOR_INDEX_MAX_DIMENSION,
            VECTOR_INDEX_MAX_DIMENSION + 1,
            3072,
            HALFVEC_INDEX_MAX_DIMENSION,
        ] {
            assert!(PgVectorAdapter::is_indexable_dimension(dim, true), "{dim}");
            assert!(
                is_fp16(dim, 100, true),
                "{dim} is indexed, so its candidates must be selected in fp16"
            );
        }
        for dim in [HALFVEC_INDEX_MAX_DIMENSION + 1, 8192] {
            assert!(!PgVectorAdapter::is_indexable_dimension(dim, true), "{dim}");
            assert!(
                !is_fp16(dim, 100, true),
                "{dim} is not indexed, so ordering it in fp16 would move rows \
                 across the LIMIT boundary for nothing"
            );
        }
    }

    /// Without `halfvec` (pgvector below 0.7) the index is the full-precision
    /// one, which pgvector cannot build past 2000 dimensions. A 3072-d
    /// collection there must stay on the exact scan: no index, no guard for a
    /// short index answer, and full-precision ordering.
    #[test]
    fn without_halfvec_the_ceiling_is_the_full_precision_opclass() {
        assert!(PgVectorAdapter::is_indexable_dimension(
            VECTOR_INDEX_MAX_DIMENSION,
            false
        ));
        for dim in [VECTOR_INDEX_MAX_DIMENSION + 1, 3072] {
            assert!(
                !PgVectorAdapter::is_indexable_dimension(dim, false),
                "{dim}"
            );
            assert!(
                !PgVectorAdapter::ann_scan_is_approximate(dim, 100, false, false),
                "{dim} has no index on this server, so its scan is exact"
            );
            assert!(!is_fp16(dim, 100, false), "{dim}");
        }
    }

    /// The bulk-load case, which `VectorDB::begin_bulk_load` calls "a hint,
    /// never a semantic change … served by exact scan meanwhile". A collection
    /// whose index is dropped for the rest of the load has nothing to match, so
    /// entering a scope must not quietly move rows across the `LIMIT` boundary.
    #[test]
    fn a_collection_with_its_index_dropped_is_ordered_exactly() {
        assert!(
            indexed_is_fp16(384, 100, true, false),
            "the control: the very same search is fp16 while the index is there"
        );
        assert!(
            !indexed_is_fp16(384, 100, true, true),
            "an indexless collection must be ordered exactly, or a bulk load \
             changes what a search returns"
        );
        // The three already-exact cases stay exact — the flag can only remove
        // fp16, never add it.
        assert!(!indexed_is_fp16(
            HALFVEC_INDEX_MAX_DIMENSION + 1,
            100,
            true,
            true
        ));
        assert!(
            !indexed_is_fp16(3072, 100, true, true),
            "a wide collection found without its index is ordered exactly too"
        );
        assert!(!indexed_is_fp16(384, HNSW_EF_SEARCH_MAX + 1, true, true));
        assert!(!indexed_is_fp16(384, 100, false, true));
    }
}

/// Cases for the per-statement session settings a search carries.
///
/// No feature and no database: the builders are pure functions of
/// `tuned_sessions`, the probed pgvector version and `top_k`, which is the whole
/// reason they take those as arguments rather than reading `self`. What they
/// protect
/// is that an adapter built by [`PgVectorAdapter::from_connection`] — where the
/// pool belongs to the caller and `new`'s connection options were never
/// applied — answers the same as one built by [`PgVectorAdapter::new`], while
/// `new`'s own pools keep the single-round-trip fast path.
#[cfg(test)]
#[allow(
    clippy::expect_used,
    reason = "test code — panics are acceptable failures"
)]
mod session_locals_tests {
    use super::{
        HNSW_EF_SEARCH_MAX, HNSW_EF_SEARCH_SESSION, INDEX_STEER_LOCAL, INLINE_VECTOR_MAX_DIMENSION,
        ITERATIVE_SCAN_LOCAL, ITERATIVE_SCAN_MIN_VERSION, PLAN_CACHE_LOCAL, PgVectorAdapter,
        iterative_scan_in_extversion,
    };

    /// The gate's own boundary, like `halfvec_gate_tests` does for 0.7.
    #[test]
    fn the_iterative_scan_gate_opens_at_0_8() {
        for (raw, want) in [
            ("0.8.2", true),
            ("0.8.0", true),
            ("0.8", true),
            ("1.0.0", true),
            ("0.10.0", true),
            ("0.7.4", false),
            ("0.7", false),
            ("0.6.2", false),
            ("", false),
            ("unknown", false),
        ] {
            assert_eq!(
                iterative_scan_in_extversion(raw),
                want,
                "pgvector {raw:?} must resolve to iterative_scan = {want} (gate at {}.{})",
                ITERATIVE_SCAN_MIN_VERSION.0,
                ITERATIVE_SCAN_MIN_VERSION.1,
            );
        }
    }

    /// `new()`'s pools: one plain statement for an ordinary search, and never a
    /// repeat of what the connection options already carry.
    #[test]
    fn an_owned_pool_keeps_the_single_round_trip_fast_path() {
        assert_eq!(
            PgVectorAdapter::ann_search_locals(true, true, 100, 384, true, false),
            None,
            "a top-100 search on our own pool must stay one plain statement"
        );
        assert_eq!(PgVectorAdapter::filtered_search_locals(true), None);

        // Above the session ef_search it does need a transaction — but only for
        // ef_search; the rest is already on the connection.
        let locals = PgVectorAdapter::ann_search_locals(
            true,
            true,
            HNSW_EF_SEARCH_SESSION,
            384,
            true,
            false,
        )
        .expect("2 x top_k is past the session ef_search, so this must set one");
        assert!(locals.contains("hnsw.ef_search"));
        assert!(
            !locals.contains("iterative_scan") && !locals.contains("plan_cache_mode"),
            "repeating the connection options would cost every search a \
             transaction it does not need: {locals}"
        );
    }

    /// `from_connection()`: the caller's pool never saw `new`'s options, so each
    /// search has to bring them. This is free — `tuned_sessions == false`
    /// already forces a `SET LOCAL ef_search`, so the transaction and its one
    /// round trip exist either way.
    #[test]
    fn a_caller_owned_pool_carries_the_ann_settings_per_statement() {
        let locals = PgVectorAdapter::ann_search_locals(false, true, 100, 384, true, false)
            .expect("a connection we did not open has no session tuning at all");
        assert!(
            locals.contains("hnsw.ef_search"),
            "ef_search still has to cover top_k: {locals}"
        );
        assert!(
            locals.contains(ITERATIVE_SCAN_LOCAL),
            "without iterative_scan an HNSW scan whose beam runs dry returns \
             fewer than top_k rows and says nothing: {locals}"
        );
        assert!(
            locals.contains(PLAN_CACHE_LOCAL),
            "without force_custom_plan a cached generic plan costs the search \
             blind: {locals}"
        );

        // Past the ef_search ceiling the exact scan is forced instead, and the
        // rest still has to come along.
        let huge = PgVectorAdapter::ann_search_locals(
            false,
            true,
            HNSW_EF_SEARCH_MAX + 1,
            384,
            true,
            false,
        )
        .expect("the exact-scan settings are always needed");
        assert!(huge.contains("enable_indexscan = off"));
        assert!(huge.contains(PLAN_CACHE_LOCAL));

        // The filtered search keeps the index out of the query on purpose, so
        // it needs none of the ANN levers — but it is the measured case for
        // force_custom_plan, and today it is the one search path that would
        // otherwise run with no settings at all.
        assert_eq!(
            PgVectorAdapter::filtered_search_locals(false).as_deref(),
            Some(PLAN_CACHE_LOCAL),
        );
    }

    /// The version gate. pgvector marks the `hnsw.` GUC prefix reserved, so on
    /// an extension older than [`ITERATIVE_SCAN_MIN_VERSION`] that `SET LOCAL`
    /// is `unrecognized configuration parameter` — an error that aborts the
    /// transaction and takes the search with it, which is strictly worse than
    /// the short result it was meant to prevent. `plan_cache_mode` is core
    /// Postgres and must still come along.
    #[test]
    fn an_older_pgvector_gets_no_iterative_scan_and_still_gets_the_rest() {
        let locals = PgVectorAdapter::ann_search_locals(false, false, 100, 384, true, false)
            .expect("ef_search and plan_cache_mode are still needed");
        assert!(
            !locals.contains("iterative_scan"),
            "setting a GUC this pgvector does not define fails the search: {locals}"
        );
        assert!(locals.contains("hnsw.ef_search"), "{locals}");
        assert!(locals.contains(PLAN_CACHE_LOCAL), "{locals}");

        // The gate is about the older extension only; `hnsw.ef_search` has
        // existed since 0.5, so it is never gated.
        assert_eq!(
            PgVectorAdapter::untuned_session_locals(false, false),
            [PLAN_CACHE_LOCAL]
        );
        assert_eq!(
            PgVectorAdapter::untuned_session_locals(false, true),
            [ITERATIVE_SCAN_LOCAL, PLAN_CACHE_LOCAL]
        );
        assert!(PgVectorAdapter::untuned_session_locals(true, true).is_empty());
    }

    /// A collection whose index a bulk load dropped must be kept off *every*
    /// index, not merely off the fp16 one.
    ///
    /// Ordering in full precision ([`PgVectorAdapter::candidate_order_expr`])
    /// is not enough on its own, and that is the hole this pins: `vector <=>
    /// $1::vector` is precisely what the legacy `<coll>_vector_hnsw` index
    /// serves, so on a store upgraded from before the half-precision change the
    /// "exact scan meanwhile" of [`VectorDB::begin_bulk_load`] would be an
    /// approximate scan over an index this adapter never built. Turning the
    /// index paths off is the only form no stray index can defeat.
    #[test]
    fn an_indexless_collection_is_kept_off_every_index() {
        // The case that matters most: our own pool at an ordinary top_k, which
        // is the one combination that otherwise takes the `None` fast path and
        // so sends no settings at all.
        let locals = PgVectorAdapter::ann_search_locals(true, true, 100, 384, true, true)
            .expect("an indexless collection can never take the no-settings fast path");
        assert!(
            locals.contains("enable_indexscan = off") && locals.contains("enable_bitmapscan = off"),
            "a stray index would otherwise serve the full-precision ordering: {locals}"
        );
        assert!(
            !locals.contains("hnsw.ef_search"),
            "there is no index scan left to widen, so ef_search is dead weight: {locals}"
        );

        // The control: the very same search keeps the fast path while the index
        // is there.
        assert_eq!(
            PgVectorAdapter::ann_search_locals(true, true, 100, 384, true, false),
            None
        );

        // A caller-owned pool still brings the rest along, and the branch that
        // already forced the exact scan must not now send it twice.
        let untuned = PgVectorAdapter::ann_search_locals(false, true, 100, 384, true, true)
            .expect("a connection we did not open has no session tuning at all");
        assert!(untuned.contains("enable_indexscan = off"), "{untuned}");
        assert!(untuned.contains(PLAN_CACHE_LOCAL), "{untuned}");
        let huge =
            PgVectorAdapter::ann_search_locals(true, true, HNSW_EF_SEARCH_MAX + 1, 384, true, true)
                .expect("past the ef_search ceiling the exact scan is forced anyway");
        assert_eq!(
            huge.matches("enable_indexscan = off").count(),
            1,
            "the two reasons for an exact scan must not stack: {huge}"
        );
    }

    /// An approximate search of a collection whose vectors are out of line is
    /// steered off the sequential scan, which the planner costs blind to TOAST
    /// and picks over the index below ~9 000 rows at 3072-d — at 6x the exact
    /// scan (`INLINE_VECTOR_MAX_DIMENSION`). Nothing else is: the steer costs
    /// our own pool its no-transaction fast path, so an inline width keeps it,
    /// and an exact search must keep its own sequential scan.
    #[test]
    fn only_an_indexed_out_of_line_search_is_steered_onto_the_index() {
        let steered = PgVectorAdapter::ann_search_locals(true, true, 100, 3072, true, false)
            .expect("an out-of-line approximate search cannot take the fast path");
        assert!(steered.contains(INDEX_STEER_LOCAL), "{steered}");
        assert!(
            !steered.contains("hnsw.ef_search"),
            "the session ef_search already covers top-100: {steered}"
        );
        // Past the session ef_search both come along, in one round trip.
        let wide = PgVectorAdapter::ann_search_locals(true, true, 500, 3072, true, false)
            .expect("ef_search and the steer");
        assert!(
            wide.contains("hnsw.ef_search = 1000") && wide.contains(INDEX_STEER_LOCAL),
            "{wide}"
        );

        // The boundary: the widest inline vector keeps the fast path.
        assert_eq!(
            PgVectorAdapter::ann_search_locals(
                true,
                true,
                100,
                INLINE_VECTOR_MAX_DIMENSION,
                true,
                false
            ),
            None
        );
        assert!(
            PgVectorAdapter::ann_search_locals(
                true,
                true,
                100,
                INLINE_VECTOR_MAX_DIMENSION + 1,
                true,
                false
            )
            .is_some_and(|l| l.contains(INDEX_STEER_LOCAL))
        );

        // Exact searches: indexless, a top_k past the ef_search ceiling, a
        // width with no index on this server (pre-halfvec 3072, or past 4000).
        for (top_k, dim, halfvec, indexless) in [
            (100, 3072, true, true),
            (HNSW_EF_SEARCH_MAX + 1, 3072, true, false),
            (100, 3072, false, false),
            (100, 4001, true, false),
        ] {
            let locals =
                PgVectorAdapter::ann_search_locals(true, true, top_k, dim, halfvec, indexless)
                    .unwrap_or_default();
            assert!(
                !locals.contains("enable_seqscan"),
                "top_k {top_k}, {dim}-d, halfvec {halfvec}, indexless {indexless} \
                 has no index to steer onto: {locals:?}"
            );
        }
    }

    /// Every statement is a complete `SET LOCAL …`, joined so the whole string
    /// is one simple-query round trip — a missing separator would make the
    /// *first* setting a syntax error, failing every search.
    #[test]
    fn the_locals_are_semicolon_separated_set_local_statements() {
        let locals = PgVectorAdapter::ann_search_locals(
            false,
            true,
            HNSW_EF_SEARCH_MAX + 1,
            384,
            true,
            false,
        )
        .expect("the exact-scan settings are always needed");
        for stmt in locals.split("; ") {
            assert!(
                stmt.starts_with("SET LOCAL ") && !stmt.contains(';'),
                "not a single SET LOCAL statement: {stmt:?} in {locals:?}"
            );
        }
    }
}

// ---------------------------------------------------------------------------
// Table / column identifiers for sea_query (`_vector_collections`)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
enum VColl {
    Table,
    CollectionName,
    DataType,
    FieldName,
    Dimension,
}

impl Iden for VColl {
    fn unquoted(&self) -> &str {
        match self {
            Self::Table => "_vector_collections",
            Self::CollectionName => "collection_name",
            Self::DataType => "data_type",
            Self::FieldName => "field_name",
            Self::Dimension => "dimension",
        }
    }
}

/// Migration version recorded by this adapter's migrator (see `migrator`).
///
/// Older builds tracked this in the default `seaql_migrations`; newer builds use
/// `seaql_migrations_pgvector`. The constant is used to purge the stale legacy
/// row during init — see [`cleanup_legacy_seaql_migrations`].
const PGVECTOR_MIGRATION_VERSION: &str = "m20250101_000001_create_pgvector_extension";

/// Remove this adapter's stale bookkeeping row from the *default*
/// `seaql_migrations` table that older builds may have left behind.
///
/// # Why
/// This adapter now tracks its migrations in `seaql_migrations_pgvector`. In an
/// "everything in one Postgres" deployment the core/relational migrator owns the
/// default `seaql_migrations`. If an older build had recorded
/// [`PGVECTOR_MIGRATION_VERSION`] there, the core migrator would treat it as a
/// foreign "applied but its file is missing" version and abort. We delete only
/// the version this adapter itself defines — never a core/relational version — so
/// the operation is safe and idempotent. A no-op on fresh installs where the
/// default table does not (yet) exist.
///
/// Only the table in `current_schema()` is considered. A bare
/// `to_regclass('seaql_migrations')` resolves through the whole `search_path`,
/// so an adapter whose own schema has no such table would delete from the
/// next schema's: a per-dataset schema pinned with `search_path = ds_…,
/// public` (`docs/design/per-dataset-storage.md`) would reach the relational
/// store's table in `public`.
///
/// # Residual
/// This only helps when this adapter initialises. If the core migrator runs
/// *first* against a DB that still holds the legacy row it aborts before this
/// cleanup can run; such a DB needs a one-time manual
/// `DELETE FROM seaql_migrations WHERE version = 'm20250101_000001_create_pgvector_extension'`.
async fn cleanup_legacy_seaql_migrations(db: &impl ConnectionTrait) -> VectorDBResult<()> {
    // `PGVECTOR_MIGRATION_VERSION` is a compile-time constant with no user input,
    // so inlining it into the DO block carries no injection risk. A NULL
    // `current_schema()` (no schema on the path exists) makes the whole
    // `to_regclass` argument NULL, so the block does nothing.
    let sql = format!(
        "DO $$ BEGIN \
             IF to_regclass(quote_ident(current_schema()) || '.seaql_migrations') IS NOT NULL THEN \
                 DELETE FROM seaql_migrations WHERE version = '{PGVECTOR_MIGRATION_VERSION}'; \
             END IF; \
         END $$;"
    );
    db.execute_unprepared(&sql).await.map_err(|e| {
        VectorDBError::StorageError(format!("PGVector legacy migration cleanup failed: {e}"))
    })?;
    Ok(())
}

/// Run this adapter's migrations (and the legacy cleanup) in one transaction
/// that holds an advisory lock on the schema it migrates.
///
/// sea-orm's migrator is not safe to run concurrently against one fresh
/// schema: two `CREATE TABLE IF NOT EXISTS` that both pass the check collide on
/// the catalog's unique index. Per-dataset storage makes that the common case,
/// not a deploy-time accident, because the first concurrent uses of a dataset
/// open its new database (or schema) from several pools at once. The lock key
/// follows Python's provisioning locks (`databases/postgres/admin.py`); it is
/// per database, as every advisory lock is, and per `current_schema()`.
async fn migrate(db: &DatabaseConnection) -> VectorDBResult<()> {
    let failed =
        |e: sea_orm::DbErr| VectorDBError::StorageError(format!("PGVector migration failed: {e}"));
    let txn = db.begin().await.map_err(failed)?;
    txn.execute_unprepared(
        "SELECT pg_advisory_xact_lock(hashtext('cognee_provisioning'), \
         hashtext('pgvector_migrations:' || coalesce(current_schema(), '')))",
    )
    .await
    .map_err(failed)?;
    cleanup_legacy_seaql_migrations(&txn).await?;
    migrator::Migrator::up(&txn, None).await.map_err(failed)?;
    txn.commit().await.map_err(failed)
}

/// The connection's own schema when it is not `public` (see
/// `PgVectorAdapter::own_schema`). Every pooled connection is opened with the
/// same options, so one probe answers for the pool.
///
/// Read once, here, at construction: a schema dropped *before* the adapter is
/// built has already fallen off `search_path`, so `current_schema()` answers
/// `public` and the adapter runs unpinned. Only a drop after construction is
/// caught, by the qualified statements failing.
async fn own_schema(db: &DatabaseConnection) -> VectorDBResult<Option<String>> {
    let failed = |e: sea_orm::DbErr| {
        VectorDBError::StorageError(format!("PGVector schema probe failed: {e}"))
    };
    let row = db
        .query_one_raw(Statement::from_string(
            DatabaseBackend::Postgres,
            "SELECT current_schema() AS schema",
        ))
        .await
        .map_err(failed)?;
    let schema = match row {
        Some(row) => row
            .try_get::<Option<String>>("", "schema")
            .map_err(failed)?,
        None => None,
    };
    match schema {
        Some(schema) if schema == "public" => Ok(None),
        Some(schema) => Ok(Some(schema)),
        // No schema on `search_path` exists, so there is nowhere this adapter's
        // tables could live; the migrations above cannot have succeeded either.
        None => Err(VectorDBError::StorageError(
            "PGVector schema probe failed: no schema on search_path exists".to_string(),
        )),
    }
}

/// `name` as a double-quoted SQL identifier, with embedded quotes doubled.
fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// Close a pool's idle connections now and mark it closed, without waiting for
/// a query still in flight: how `close_by_ref` behaved before sqlx 0.9.
///
/// sqlx 0.9's `Pool::close` future closes the idle connections only once every
/// checked-out one is back, so awaiting it would wait out the in-flight query
/// and keep the idle backends open meanwhile. A connection checked out of a
/// closed pool is closed when it is dropped (sqlx documents this), so nothing is
/// left behind; the running query finishes normally.
async fn close_pool_now(pool: &sea_orm::sqlx::PgPool) {
    while let Some(idle) = pool.try_acquire() {
        let _ = idle.close().await;
    }
    // Calling `close` marks the pool closed; its future is only the wait.
    drop(pool.close());
}

/// Vector database backed by PostgreSQL + pgvector extension.
///
/// Requires a PostgreSQL instance with the `vector` extension installed (the
/// adapter will attempt `CREATE EXTENSION IF NOT EXISTS vector` on startup).
pub struct PgVectorAdapter {
    db: DatabaseConnection,
    /// Index-build tuning (`vector.pgvector`); see [`PgVectorTuning`].
    tuning: PgVectorTuning,
    /// `VECTOR_COLLECTION_DIMENSIONS`: the collections that keep only the
    /// first numbers of each vector (see [`Self::with_collection_dimensions`]).
    collection_dimensions: CollectionDimensions,
    dimension: usize,
    /// Whether this adapter opened `db` itself and may therefore close it.
    ///
    /// Load-bearing, not defensive: [`Self::from_connection`] wraps a connection
    /// the *caller* owns, and in the single-shared-Postgres layout that caller is
    /// the relational store. Closing it from a vector teardown would turn a leak
    /// fix into an outage. Neither in-tree factory takes that path today, but
    /// both constructors are public API.
    owns_pool: bool,
    /// Every pooled connection was opened with [`Self::new`]'s session options —
    /// [`HNSW_EF_SEARCH_SESSION`] as `hnsw.ef_search`, plus
    /// `hnsw.iterative_scan` and `plan_cache_mode` — so an ANN search with
    /// `top_k` up to that runs as one plain statement instead of
    /// `BEGIN; SET LOCAL …; SELECT; COMMIT`.
    ///
    /// `false` for [`Self::from_connection`], where the searches carry the same
    /// settings themselves as `SET LOCAL`s (see
    /// [`Self::untuned_session_locals`]) — they already open a transaction for
    /// `ef_search`, so correctness does not depend on which constructor a caller
    /// used, only the round trip does.
    tuned_sessions: bool,
    /// Collections known to exist, so `has_collection` — called before every
    /// search and upsert by the retrievers and the indexer — is a lookup
    /// instead of a round trip. Only positive answers are cached; a
    /// collection dropped behind this adapter's back (another process) is
    /// evicted on the first "relation does not exist" error.
    known: RwLock<HashSet<String>>,
    /// The vector width each collection was created with (its
    /// `_vector_collections.dimension`), so every search can refuse a query of
    /// another width without a registry round trip — see
    /// [`Self::require_query_width`], which re-reads the row before refusing
    /// from a cached width. Evicted with [`Self::known`].
    widths: RwLock<HashMap<String, usize>>,
    /// Bulk-load scope state (see [`VectorDB::begin_bulk_load`]).
    bulk: std::sync::Mutex<BulkLoad>,
    /// Whether the installed `vector` extension has the `halfvec` type, probed
    /// once at construction (see [`probe_pgvector_features`]).
    ///
    /// `false` puts both the index and the search ordering back on
    /// full-precision `vector`: correct on every pgvector version, just a
    /// larger index and a slower scan. It is not a tuning knob — below
    /// [`HALFVEC_MIN_VERSION`] the half-precision expression does not parse,
    /// so every similarity search would fail with `type "halfvec" does not
    /// exist`.
    halfvec: bool,
    /// Whether the installed `vector` extension has `hnsw.iterative_scan`,
    /// probed in the same query as [`Self::halfvec`].
    ///
    /// Only `!tuned_sessions` adapters consult it, and only to decide whether a
    /// search may `SET LOCAL` that setting at all; see
    /// [`Self::untuned_session_locals`].
    iterative_scan: bool,
    /// Collections whose index this adapter has already checked — see
    /// [`Self::check_vector_index`]. Membership means "checked", not "warned",
    /// so that probe runs at most once per collection per process.
    index_checked: RwLock<HashSet<String>>,
    /// Collections found without a usable HNSW index, with when that was last
    /// confirmed. Searches treat them as indexless (see [`Self::is_unindexed`])
    /// until the index is built — by this adapter, which clears the entry, or
    /// by anything else, which the [`UNINDEXED_RECHECK`] re-probe notices.
    unindexed: RwLock<HashMap<String, std::time::Instant>>,
    /// This adapter's own schema (`current_schema()` at construction, where
    /// its migrations put its tables) when it is not `public` — a per-dataset schema of
    /// the shared-database mode, pinned with `search_path = ds_…, public`
    /// (`docs/design/per-dataset-storage.md`).
    ///
    /// `public` has to stay on that path, because the `vector` extension's
    /// types and operators live there; but then an unqualified collection
    /// table this schema does not have resolves to `public`'s table of the same
    /// name, which in a database that once held the shared store is every
    /// dataset's data. So a pinned adapter treats a collection that is not in
    /// its own `_vector_collections` as missing before it touches the table
    /// (see [`Self::in_own_schema`]). An adapter on `public` keeps the plain
    /// single-statement paths.
    ///
    /// Every collection table, the `_vector_collections` registry and every
    /// `DROP INDEX` of a pinned adapter is also schema-qualified with it (see
    /// [`Self::qualified`]): if another instance drops the schema
    /// (`delete_dataset` → `DROP SCHEMA … CASCADE`), Postgres silently skips the
    /// missing schema on `search_path`, so bare names would start resolving to
    /// `public` — its registry, its tables, and a `CREATE TABLE` landing there.
    /// Qualified, they fail with "does not exist" instead. Python names its
    /// collection tables the same way (topoteretes/cognee@351fc3274
    /// cognee/infrastructure/databases/vector/pgvector/PGVectorAdapter.py:505-513,
    /// `_qualified_table`); qualifying the registry (which Python does not
    /// have) and the index drops is Rust-only hardening.
    own_schema: Option<String>,
}

/// What [`PgVectorAdapter::probe_vector_index`] read about one collection.
#[derive(Debug, Clone, Copy)]
struct IndexProbe {
    /// Whether its registered dimension gets an HNSW index on this server
    /// ([`PgVectorAdapter::is_indexable_dimension`]).
    indexable: bool,
    /// State of the index this adapter builds for it: `None` when missing,
    /// else whether it is valid.
    current: Option<bool>,
    /// State of the legacy full-precision index, on a pgvector with `halfvec`
    /// (always `None` without it, where that is the current one).
    legacy: Option<bool>,
}

/// Open bulk-load scopes, and per collection the points written in them and
/// whether its HNSW index was dropped for the rest of the load.
#[derive(Debug, Default)]
struct BulkLoad {
    depth: usize,
    written: HashMap<String, i64>,
    /// Collection -> vector dimension of the index to build at scope end.
    deferred: HashMap<String, usize>,
    /// Collection -> the last `count(*)` of it taken in this bulk load.
    ///
    /// The deferral decision needs the collection's live size, and reading it
    /// per batch is a `count(*)` per batch: an incremental re-cognify into a
    /// large collection in small batches never reaches
    /// `BULK_DEFER_RATIO x total`, so it pays a scan-sized count for every
    /// batch and never even gets the deferral — the exact opposite of the
    /// intent, in the scenario the scope exists for. A remembered count plus
    /// `written` brackets the live size tightly enough to answer most batches
    /// without reading anything; see [`bulk_defer_reached`].
    live_rows: HashMap<String, LiveRows>,
    /// Collection -> points announced by
    /// [`VectorDB::announce_bulk_write`] and already counted into `written`,
    /// but not yet handed over by a batch. A batch consumes this credit before
    /// adding to `written`, so a write split into windows is counted once and
    /// its deferral is decided on the first window, as a single call would be.
    prepaid: HashMap<String, i64>,
}

impl BulkLoad {
    /// Take back the announcement credit no batch drew down, and the points it
    /// counted into `written` ahead of them.
    ///
    /// Run at every scope end, nested or not, because that is where the trait
    /// says an announcement lapses: `index_data_points` announces inside a
    /// scope of its own, so whatever is left when that scope closes — a write
    /// that failed part-way, or windows the id fold made smaller than the
    /// announced total — was never written and must not count towards the
    /// enclosing load's deferral decision. Withdrawing early is the safe
    /// direction: a batch the credit no longer covers is counted when it lands.
    fn withdraw_prepaid(&mut self) {
        for (coll, credit) in std::mem::take(&mut self.prepaid) {
            if let Some(w) = self.written.get_mut(&coll) {
                *w = w.saturating_sub(credit).max(0);
            }
        }
    }
}

/// A `count(*)` of one collection, and the point in the load it was taken at.
#[derive(Debug, Clone, Copy)]
struct LiveRows {
    /// What the count returned.
    rows: i64,
    /// [`BulkLoad::written`] for the batches that were already *in the
    /// table* when the count ran — the deciding batch is counted into
    /// `written` before it is written, so this is one batch behind it. The
    /// rows the collection may have gained since are `written - counted_at`.
    counted_at: i64,
}

impl PgVectorAdapter {
    /// Apply index-build tuning (`vector.pgvector`, see [`PgVectorConfig`]).
    #[must_use]
    pub fn with_tuning(mut self, tuning: PgVectorTuning) -> Self {
        self.tuning = tuning;
        self
    }

    /// Apply `VECTOR_COLLECTION_DIMENSIONS` (Python's
    /// `collection_vector_length`): a collection it names is created at its
    /// length (`vector(N)` and its `_vector_collections` row), every vector
    /// written to it is cut to the length it holds, and every query is cut the
    /// same way. A collection keeps the length it was created with; a write or
    /// a query to one the setting now gives another length is refused with
    /// [`VectorDBError::DimensionMismatch`]. Empty (the default), every
    /// collection keeps the embedding model's length.
    #[must_use]
    pub fn with_collection_dimensions(
        mut self,
        collection_dimensions: CollectionDimensions,
    ) -> Self {
        self.collection_dimensions = collection_dimensions;
        self
    }

    /// Connect to an existing PostgreSQL database and run pgvector migrations.
    ///
    /// The database must already exist. Use [`Self::from_connection`] to share
    /// a connection that was established elsewhere (e.g. by the database crate).
    ///
    /// # Arguments
    /// * `database_url` — Postgres connection string, e.g.
    ///   `postgres://user:pass@localhost:5432/mydb`
    /// * `dimension` — default vector dimension (e.g. 384 for BGE-Small)
    pub async fn new(database_url: &str, dimension: usize) -> VectorDBResult<Self> {
        let mut opts = ConnectOptions::new(database_url.to_string());
        opts.map_sqlx_postgres_opts(|o| {
            o.options([
                ("hnsw.ef_search", HNSW_EF_SEARCH_SESSION.to_string()),
                // pgvector 0.8+: when the beam runs dry before the LIMIT —
                // dead tuples after deletes, a beam filled with near-identical
                // vectors — keep scanning instead of silently returning fewer
                // rows. `relaxed_order` may emit rows slightly out of distance
                // order, so the searches re-sort their (at most `top_k`)
                // rows. Older pgvector ignores the unknown placeholder
                // setting. This is the cheap first line, not the guarantee:
                // a query trapped in a closed component of the graph has
                // nothing to resume from, and that case is caught by the
                // exact fallback in `candidate_select_sql`.
                ("hnsw.iterative_scan", "relaxed_order".to_string()),
                // Custom plans: sqlx caches each prepared statement per
                // connection, and a generic plan cannot see the NodeSet
                // array of `search_similar_filtered`, so it costs the GIN
                // prefilter blind and fell back to a sequential scan of every
                // wide chunk row — 40 ms p50 for a 2k-of-14k-row filter at
                // 100k, where the custom plan's bitmap scan takes 4.4 ms.
                ("plan_cache_mode", "force_custom_plan".to_string()),
                // These last two are session-wide only because this pool is
                // ours to open. `from_connection` has no such hook, so its
                // searches re-apply the same two per statement —
                // `ITERATIVE_SCAN_LOCAL` / `PLAN_CACHE_LOCAL`, via
                // `untuned_session_locals`. Keep the pairs in step.
            ])
        });
        let db = Database::connect(opts)
            .await
            .map_err(|e| VectorDBError::StorageError(format!("PGVector connect failed: {e}")))?;

        migrate(&db).await?;
        let own_schema = own_schema(&db).await?;

        debug!("PgVectorAdapter initialised (dimension={dimension})");
        let features = probe_pgvector_features(&db).await;
        Ok(Self {
            db,
            dimension,
            owns_pool: true,
            tuning: PgVectorTuning::default(),
            collection_dimensions: CollectionDimensions::default(),
            tuned_sessions: true,
            known: RwLock::new(HashSet::new()),
            widths: RwLock::new(HashMap::new()),
            bulk: std::sync::Mutex::new(BulkLoad::default()),
            halfvec: features.halfvec,
            iterative_scan: features.iterative_scan,
            index_checked: RwLock::new(HashSet::new()),
            unindexed: RwLock::new(HashMap::new()),
            own_schema,
        })
    }

    /// Wrap an existing SeaORM `DatabaseConnection` (must be Postgres).
    ///
    /// The caller is responsible for ensuring the database already exists
    /// (the connection proves it does). Only the pgvector extension and
    /// bookkeeping table are created if missing.
    ///
    /// The session tuning [`Self::new`] puts in its pool's connection options
    /// cannot be applied here — the pool is the caller's — so the searches carry
    /// it per statement instead (`tuned_sessions: false`; see
    /// [`Self::untuned_session_locals`]). An adapter built this way answers
    /// identically to one from [`Self::new`]; it just pays a transaction per
    /// search for the privilege.
    pub async fn from_connection(db: DatabaseConnection, dimension: usize) -> VectorDBResult<Self> {
        migrate(&db).await?;
        let own_schema = own_schema(&db).await?;

        let features = probe_pgvector_features(&db).await;
        Ok(Self {
            db,
            dimension,
            owns_pool: false,
            tuning: PgVectorTuning::default(),
            collection_dimensions: CollectionDimensions::default(),
            tuned_sessions: false,
            known: RwLock::new(HashSet::new()),
            widths: RwLock::new(HashMap::new()),
            bulk: std::sync::Mutex::new(BulkLoad::default()),
            halfvec: features.halfvec,
            iterative_scan: features.iterative_scan,
            index_checked: RwLock::new(HashSet::new()),
            unindexed: RwLock::new(HashMap::new()),
            own_schema,
        })
    }

    /// Close this adapter's **own** Postgres pool, so its server-side backends go
    /// away now rather than whenever the last `Arc` happens to be dropped.
    ///
    /// The vector twin of `PgGraphAdapter::close`; that method carries the full
    /// measurement table. The short version: a drop of an *idle* pool does drain
    /// (in ~4 ms), so the leak is not "drop never works" — it is that (a) a
    /// retained `Arc` never gets dropped at all, which is exactly the HTTP
    /// server's `AppState` shape and leaves 10 backends open for the life of the
    /// process, and (b) with one query in flight a drop pins the entire pool until
    /// that query finishes, where `close_by_ref` reclaims the idle connections
    /// immediately. This adapter's pool is separate from both the relational pool
    /// and the graph adapter's — a warm `ComponentManager` on Postgres holds
    /// three.
    ///
    /// A **no-op when the connection came from [`Self::from_connection`]**, and
    /// idempotent.
    pub async fn close(&self) -> VectorDBResult<()> {
        // A bulk load cut short by close() still leaves every collection
        // indexed *and* analysed — the same two steps `end_bulk_load` runs, in
        // the same order, because close() is the other way a load can end
        // (`BulkLoadGuard`'s `Drop` closes the scope without being able to
        // await either of them). Skipping the `ANALYZE` would leave a
        // collection filled faster than autovacuum's naptime planned from
        // `reltuples = -1` or a count from its first batch, which is the exact
        // problem that step was added for.
        let pending = self.take_deferred(true);
        let written = self.take_written(true);
        let built = self.build_deferred(pending).await;
        let analyzed = self.analyze(written).await;
        let maintained = built.and(analyzed);
        if !self.owns_pool {
            maintained?;
            debug!("PgVectorAdapter::close is a no-op for a caller-owned connection");
            return Ok(());
        }
        if matches!(
            self.db.inner,
            sea_orm::DatabaseConnectionType::SqlxPostgresPoolConnection(_)
        ) {
            close_pool_now(self.db.get_postgres_connection_pool()).await;
            return maintained;
        }
        let closed =
            self.db.close_by_ref().await.map_err(|e| {
                VectorDBError::StorageError(format!("PGVector pool close failed: {e}"))
            });
        maintained?;
        closed
    }

    /// Deferred index builds to run now: all of them when `force` (close) or
    /// when the last open scope just ended.
    ///
    /// **Read, not drained.** An entry leaves `BulkLoad::deferred` only when its
    /// `CREATE INDEX` has committed, in [`Self::build_deferred`], and that is
    /// load-bearing twice over. Draining here made [`Self::is_deferred`] answer
    /// `false` from the moment the build *started*:
    ///
    /// - For the ~18 s a 209k-row build takes (measured; see
    ///   [`BULK_DEFER_RATIO`]) the collection has no index and no search knows
    ///   it, so every concurrent search would be ordered in fp16 over a
    ///   sequential scan and served without [`Self::exact_scan_locals`] — the
    ///   two deviations the indexless path exists to prevent, in the window
    ///   where a post-cognify search is most likely. The build takes only a
    ///   `SHARE` lock, so those searches do run rather than waiting for it.
    /// - If the build *fails* — `ENOSPC`, `statement_timeout`, a lock wait, or
    ///   the `finish()` future dropped mid-build by a client disconnect, which
    ///   closes the connection and cancels the build — the collection was left
    ///   with no index and nothing recorded. The next bulk load would not
    ///   re-defer it (`vector_index_state` answers `None`, so
    ///   [`Self::upsert_points`] skips that branch), [`Self::close`] would have
    ///   nothing left to build, and only a manual `vector-reindex` could
    ///   repair it. Keeping the entry makes the next scope's end, or `close`,
    ///   try again.
    ///
    /// `force` still zeroes the depth, because a `close` ends every open scope
    /// whether or not its builds succeed.
    #[allow(clippy::expect_used, reason = "lock poison is unrecoverable")]
    fn take_deferred(&self, force: bool) -> Vec<(String, usize)> {
        // lock poison is unrecoverable
        let mut b = self.bulk.lock().expect("bulk-load state lock");
        if !force && b.depth > 0 {
            return Vec::new();
        }
        if force {
            b.depth = 0;
        }
        let mut out: Vec<(String, usize)> = b
            .deferred
            .iter()
            .map(|(coll, dim)| (coll.clone(), *dim))
            .collect();
        out.sort();
        out
    }

    /// Forget everything an open bulk-load scope is tracking for `coll`,
    /// because `coll` no longer exists.
    ///
    /// [`VectorDB::delete_collection`] used to evict only the `known` cache, so
    /// a dataset deleted while a cognify run held a scope open left the
    /// collection in `deferred` / `written` / `live_rows` and poisoned the end
    /// of that scope: `build_deferred` failed on the missing relation, and the
    /// `ANALYZE` pass failed on it too. Both are reachable from one concurrent
    /// delete on the HTTP server. There is nothing to reconcile for a table
    /// that is gone — not an index to build, not statistics to collect, and the
    /// next load must count its rows afresh if the name comes back.
    #[allow(clippy::expect_used, reason = "lock poison is unrecoverable")]
    fn forget_bulk(&self, coll: &str) {
        // lock poison is unrecoverable
        let mut b = self.bulk.lock().expect("bulk-load state lock");
        b.deferred.remove(coll);
        b.written.remove(coll);
        b.live_rows.remove(coll);
        b.prepaid.remove(coll);
    }

    /// Forget `coll`'s deferred build, now that its index is back.
    #[allow(clippy::expect_used, reason = "lock poison is unrecoverable")]
    fn clear_deferred(&self, coll: &str) {
        // lock poison is unrecoverable
        self.bulk
            .lock()
            .expect("bulk-load state lock")
            .deferred
            .remove(coll);
    }

    /// Collections written in the bulk-load scopes that just ended (all
    /// open scopes when `force`), for the end-of-load `ANALYZE`.
    ///
    /// Also drops the cached row counts: they are per load, and the next one
    /// must count again against a collection this one has grown.
    #[allow(clippy::expect_used, reason = "lock poison is unrecoverable")]
    fn take_written(&self, force: bool) -> Vec<String> {
        // lock poison is unrecoverable
        let mut b = self.bulk.lock().expect("bulk-load state lock");
        if !force && b.depth > 0 {
            return Vec::new();
        }
        b.live_rows.clear();
        b.prepaid.clear();
        let mut out: Vec<String> = b.written.drain().map(|(k, _)| k).collect();
        out.sort();
        out
    }

    /// `ANALYZE` each of `colls`: a collection filled faster than
    /// autovacuum's naptime is otherwise planned with `reltuples = -1` or a
    /// count from its first batch.
    ///
    /// All are attempted and the first error is returned, like
    /// [`Self::build_deferred`]. A `?` inside the loop looked harmless and was
    /// not: `take_written` returns the collections sorted, so one failure left
    /// every collection *after* it in that order unanalysed — planned from
    /// `reltuples = -1`, which is the exact problem this step exists to
    /// prevent, and reported as a single error that named one collection. The
    /// failure is reachable without any corruption: a concurrent dataset delete
    /// on the HTTP server drops a collection this load wrote to.
    async fn analyze(&self, colls: Vec<String>) -> VectorDBResult<()> {
        let mut first_err = None;
        for coll in colls {
            if let Err(e) = self
                .db
                .execute_unprepared(&format!("ANALYZE {}", self.qualified(&coll)))
                .await
                .map_err(|e| VectorDBError::StorageError(e.to_string()))
            {
                warn!("bulk load: ANALYZE of {coll} failed, continuing: {e}");
                first_err.get_or_insert(e);
            }
        }
        first_err.map_or(Ok(()), Err)
    }

    /// Build the HNSW index of every collection whose index a bulk load
    /// dropped: one in-memory parallel build each. All are attempted; the
    /// first error is returned (a collection left unindexed still answers
    /// every search by exact scan, and `create_missing_vector_indexes`
    /// repairs it).
    ///
    /// A collection is struck off [`BulkLoad::deferred`] only once its
    /// `CREATE INDEX` has **committed** — see [`Self::take_deferred`] for why
    /// both the failure and the in-flight case need that. Until then
    /// [`Self::is_deferred`] keeps answering `true`, so a search that lands
    /// during the build is still ordered and planned as the indexless search it
    /// is.
    async fn build_deferred(&self, pending: Vec<(String, usize)>) -> VectorDBResult<()> {
        let storage = |e: sea_orm::DbErr| VectorDBError::StorageError(e.to_string());
        let mut first_err = None;
        for (coll, dimension) in pending {
            let res: VectorDBResult<()> = async {
                let rows = self
                    .db
                    .query_one_raw(Statement::from_string(
                        DatabaseBackend::Postgres,
                        format!("SELECT count(*) AS n FROM {}", self.qualified(&coll)),
                    ))
                    .await
                    .map_err(storage)?
                    .and_then(|r| r.try_get::<i64>("", "n").ok())
                    .unwrap_or(0);
                let txn = self.db.begin().await.map_err(storage)?;
                txn.execute_unprepared(&format!(
                    "SET LOCAL maintenance_work_mem = '{}kB'; \
                     SET LOCAL max_parallel_maintenance_workers = {}",
                    Self::hnsw_build_budget_kb(&self.tuning, rows, dimension),
                    self.tuning.maintenance_workers(BULK_BUILD_WORKERS)
                ))
                .await
                .map_err(storage)?;
                txn.execute_unprepared(&Self::vector_index_ddl(
                    &self.tuning,
                    &coll,
                    &self.qualified(&coll),
                    dimension,
                    false,
                    self.halfvec,
                ))
                .await
                .map_err(storage)?;
                txn.commit().await.map_err(storage)?;
                // After the commit, never before: the index is visible to
                // every other backend from here on, and only now is it true
                // that this collection is no longer indexless.
                self.clear_deferred(&coll);
                self.clear_unindexed(&coll);
                debug!("bulk load: built HNSW index on {coll} ({rows} rows)");
                Ok(())
            }
            .await;
            if let Err(e) = res {
                if self.forget_if_missing(&coll, &e) {
                    // The table went away behind this adapter's back (another
                    // process, or a `delete_collection` on another adapter over
                    // the same database). There is no index to build for a
                    // relation that does not exist, so unlike every other
                    // failure this one is *not* re-tried: keeping it would make
                    // every later scope end and every `close` fail for ever.
                    self.forget_bulk(&coll);
                    warn!(
                        "bulk load: {coll} no longer exists, so its deferred HNSW \
                         build is dropped rather than queued: {e}"
                    );
                } else {
                    warn!(
                        "bulk load: HNSW build on {coll} failed, leaving it queued for \
                         the next scope end or close(): {e}"
                    );
                }
                first_err.get_or_insert(e);
            }
        }
        first_err.map_or(Ok(()), Err)
    }

    /// Inside a bulk-load scope: whether `coll` (HNSW-indexed) should stop
    /// maintaining its index now that `incoming` more points are being
    /// written; if so it is recorded as deferred and the caller drops the
    /// index. `None` outside a scope.
    ///
    /// `incoming` is added to the running `written` count here, so this runs
    /// **exactly once per batch** — the [`BulkDefer::Recount`] answer is
    /// resolved by [`Self::bulk_recount`], which does not count the batch
    /// again.
    ///
    /// The threshold is `written >= BULK_DEFER_RATIO x the collection's live
    /// rows`, which is what the `count(*)` this adapter used to issue per
    /// batch decided. The live count is not re-read per batch; it is bracketed
    /// from the last one taken in this load, and only a `written` that falls
    /// inside the bracket needs a fresh count — see [`bulk_defer_reached`].
    ///
    /// The collection is recorded here, *before* the caller's `DROP INDEX`
    /// runs, so there is a window in which a search believes the index is gone
    /// while it is still there. That direction is harmless and does not need
    /// closing: the search is then ordered in full precision and planned with
    /// the index paths off, which is the exact scan it would have got a
    /// moment later anyway. The opposite direction — believing the index is
    /// there while it is not — is the one that changes results, and
    /// [`Self::take_deferred`] is where it is kept shut.
    #[allow(clippy::expect_used, reason = "lock poison is unrecoverable")]
    fn bulk_should_defer(&self, coll: &str, incoming: i64, dimension: usize) -> Option<BulkDefer> {
        // lock poison is unrecoverable
        let mut b = self.bulk.lock().expect("bulk-load state lock");
        if b.depth == 0 {
            return None;
        }
        if b.deferred.contains_key(coll) {
            return Some(BulkDefer::No);
        }
        // Points an announcement already counted are not counted again.
        let incoming = incoming.max(0);
        let covered = match b.prepaid.get_mut(coll) {
            Some(credit) => {
                let covered = incoming.min(*credit);
                *credit -= covered;
                covered
            }
            None => 0,
        };
        if b.prepaid.get(coll) == Some(&0) {
            b.prepaid.remove(coll);
        }
        let w = b.written.entry(coll.to_string()).or_insert(0);
        *w = w.saturating_add(incoming - covered);
        let written = *w;
        // No count yet in this load: there is nothing to bracket from.
        let Some(&LiveRows { rows, counted_at }) = b.live_rows.get(coll) else {
            return Some(BulkDefer::Recount);
        };
        let reached = bulk_defer_reached(written, rows, counted_at);
        if reached == BulkDefer::Yes {
            b.deferred.insert(coll.to_string(), dimension);
        }
        Some(reached)
    }

    /// Resolve a [`BulkDefer::Recount`]: count `coll`'s rows, remember the
    /// count, and decide again. A fresh count collapses the bracket, so this
    /// never answers `Recount` itself.
    ///
    /// The count is remembered against the `written` total as it stands now.
    /// A batch that another task is pushing concurrently may land between the
    /// `count(*)` and the lock, which makes the remembered pair pessimistic by
    /// that batch — it brackets the live size slightly low and so defers
    /// slightly early. The per-batch `count(*)` this replaces raced the same
    /// way and in the same direction.
    #[allow(clippy::expect_used, reason = "lock poison is unrecoverable")]
    async fn bulk_recount(
        &self,
        coll: &str,
        incoming: i64,
        dimension: usize,
    ) -> VectorDBResult<Option<BulkDefer>> {
        let rows = self
            .db
            .query_one_raw(Statement::from_string(
                DatabaseBackend::Postgres,
                format!("SELECT count(*) AS n FROM {}", self.qualified(coll)),
            ))
            .await
            .map_err(|e| VectorDBError::StorageError(e.to_string()))?
            .and_then(|r| r.try_get::<i64>("", "n").ok())
            .unwrap_or(0);
        // lock poison is unrecoverable
        let mut b = self.bulk.lock().expect("bulk-load state lock");
        if b.depth == 0 {
            return Ok(None);
        }
        if b.deferred.contains_key(coll) {
            return Ok(Some(BulkDefer::No));
        }
        let written = b.written.get(coll).copied().unwrap_or(0);
        let unwritten_announced = b.prepaid.get(coll).copied().unwrap_or(0);
        // The count ran before the deciding batch was written, so it describes
        // the collection as of `written - incoming` — less any announced points
        // that `written` already includes but no batch has handed over yet.
        // Remembering it against `written` instead would make the upper bound a
        // batch short, and a later, smaller batch could then be told to defer
        // before the rule says so. Deciding *now* still uses `written`, because
        // `rows` is the exact live count at this instant, not a bound.
        b.live_rows.insert(
            coll.to_string(),
            LiveRows {
                rows,
                counted_at: written
                    .saturating_sub(incoming.max(0))
                    .saturating_sub(unwritten_announced),
            },
        );
        let reached = bulk_defer_reached(written, rows, written);
        debug_assert_ne!(
            reached,
            BulkDefer::Recount,
            "a count taken at `written` leaves no band to be undecided in"
        );
        if reached == BulkDefer::Yes {
            b.deferred.insert(coll.to_string(), dimension);
        }
        Ok(Some(reached))
    }

    /// Drop any `count(*)` this bulk load remembers for `coll`, because rows
    /// have been deleted from it.
    ///
    /// [`bulk_defer_reached`]'s bracket assumes the collection only grows
    /// inside a load. A delete breaks the lower bound, so the remembered count
    /// stops being one.
    #[allow(clippy::expect_used, reason = "lock poison is unrecoverable")]
    fn forget_bulk_live_rows(&self, coll: &str) {
        // lock poison is unrecoverable
        let mut b = self.bulk.lock().expect("bulk-load state lock");
        if b.depth > 0 {
            b.live_rows.remove(coll);
        }
    }

    /// Remember `coll` as written inside the open bulk-load scope, if any.
    #[allow(clippy::expect_used, reason = "lock poison is unrecoverable")]
    fn note_bulk_write(&self, coll: &str) {
        // lock poison is unrecoverable
        let mut b = self.bulk.lock().expect("bulk-load state lock");
        if b.depth > 0 {
            b.written.entry(coll.to_string()).or_insert(0);
        }
    }

    #[allow(clippy::expect_used, reason = "lock poison is unrecoverable")]
    fn is_deferred(&self, coll: &str) -> bool {
        // lock poison is unrecoverable
        self.bulk
            .lock()
            .expect("bulk-load state lock")
            .deferred
            .contains_key(coll)
    }

    #[allow(clippy::expect_used, reason = "lock poison is unrecoverable")]
    fn is_known(&self, coll: &str) -> bool {
        // lock poison is unrecoverable
        self.known
            .read()
            .expect("collection cache lock")
            .contains(coll)
    }

    #[allow(clippy::expect_used, reason = "lock poison is unrecoverable")]
    fn remember(&self, coll: &str) {
        // lock poison is unrecoverable
        self.known
            .write()
            .expect("collection cache lock")
            .insert(coll.to_string());
    }

    #[allow(clippy::expect_used, reason = "lock poison is unrecoverable")]
    fn forget(&self, coll: &str) {
        // lock poison is unrecoverable
        self.known
            .write()
            .expect("collection cache lock")
            .remove(coll);
        self.forget_width(coll);
        // A table that is gone has no index to wait for, and one re-created
        // under the same name — possibly by another process, possibly without
        // an index — is checked afresh on its next cold `has_collection`.
        self.clear_unindexed(coll);
        self.uncheck_vector_index(coll);
    }

    /// Check `coll`'s HNSW index once per collection per process, and remember
    /// it as indexless when it has no usable one, so that its searches take the
    /// exact path ([`Self::is_unindexed`]) instead of an fp16 ordering no index
    /// serves.
    ///
    /// Two states reach this, and nothing else surfaces either:
    ///
    /// - **No valid `<coll>_halfvec_hnsw` at all**: a collection created
    ///   before this adapter indexed its width — every 3072-d collection of a
    ///   store from before [`HALFVEC_INDEX_MAX_DIMENSION`] was raised — a
    ///   `create_collection` whose best-effort index build failed, an
    ///   interrupted `CREATE INDEX CONCURRENTLY`, or another process's bulk
    ///   load that has dropped it for now.
    /// - **Only the legacy full-precision `<coll>_vector_hnsw`**: every store
    ///   upgraded from before the half-precision change, until
    ///   `vector-reindex` runs. That index cannot serve the `vector::halfvec(n)
    ///   <=> …` ordering (EXPLAIN on pgvector 0.8.2: `Seq Scan` + `Sort`).
    ///
    /// Either way the search is a sequential scan. Ordered in fp16 it would
    /// cast every stored vector on every search — 6x the exact scan at 3072-d
    /// — and, at that width, carry a steer off the sequential scan that has no
    /// index to steer onto. Marked indexless it is the exact scan
    /// `backends.md` promises. The warning names `vector-reindex`, the repair.
    ///
    /// # Why here
    /// [`VectorDB::has_collection`] is the one method the retrievers and the
    /// indexer both call before touching a collection, and its positive answer
    /// is cached ([`Self::known`]), so its *cold* path runs exactly once per
    /// collection per process — which is also already a round trip, so the
    /// catalog probe rides along with one rather than being added to a hot
    /// path. A search cannot do this itself: it would be an extra round trip
    /// per query to learn something that changes only when an index is built
    /// or dropped. A collection a search reaches without that cold path stays
    /// unprobed, and is searched as indexed — the behaviour before this check.
    ///
    /// Silent on any probe error — this is a diagnostic and an optimisation,
    /// and failing a `has_collection` over it would be worse than the scan.
    #[allow(clippy::expect_used, reason = "lock poison is unrecoverable")]
    async fn check_vector_index(&self, coll: &str) {
        {
            // lock poison is unrecoverable
            let checked = self.index_checked.read().expect("index-check cache lock");
            if checked.contains(coll) {
                return;
            }
        }
        // lock poison is unrecoverable
        if !self
            .index_checked
            .write()
            .expect("index-check cache lock")
            .insert(coll.to_string())
        {
            // Another task got there first; it does the probing.
            return;
        }

        let Some(probe) = self.probe_vector_index(coll).await else {
            // Not checked after all: let the next cold `has_collection` retry,
            // rather than leave an unindexed collection unnoticed for good.
            self.uncheck_vector_index(coll);
            return;
        };
        if !probe.indexable || probe.current == Some(true) {
            return;
        }
        self.mark_unindexed(coll);
        let current = Self::vector_index_name(coll, self.halfvec);
        if probe.legacy.is_some() {
            let legacy = Self::vector_index_name(coll, false);
            warn!(
                "collection {coll} carries only the superseded full-precision index \
                 {legacy}, which the half-precision search ordering cannot use, so its \
                 searches are exact sequential scans. Run `cognee-cli vector-reindex` \
                 (online, idempotent) to build {current} and reclaim {legacy}."
            );
        } else {
            warn!(
                "collection {coll} has no valid HNSW index {current} (never built, a \
                 failed build, or a bulk load elsewhere that has dropped it), so its \
                 searches are exact sequential scans. Run `cognee-cli vector-reindex` \
                 (online, idempotent) to build it."
            );
        }
    }

    /// Forget that `coll`'s index was checked, so the next cold
    /// `has_collection` runs [`Self::check_vector_index`] again.
    #[allow(clippy::expect_used, reason = "lock poison is unrecoverable")]
    fn uncheck_vector_index(&self, coll: &str) {
        // lock poison is unrecoverable
        self.index_checked
            .write()
            .expect("index-check cache lock")
            .remove(coll);
    }

    /// `coll`'s index state from the catalog, in one round trip: whether its
    /// registered dimension is indexable here, and the state (see
    /// [`Self::index_state`]) of its current and, on a pgvector with
    /// `halfvec`, its legacy full-precision index. `None` when the collection
    /// is not registered or the probe fails.
    ///
    /// Restricted to `current_schema()` for the reason given on
    /// [`Self::index_state`].
    async fn probe_vector_index(&self, coll: &str) -> Option<IndexProbe> {
        let (namespace, schema) = self.namespace_filter(4);
        let state = format!(
            "SELECT i.indisvalid FROM pg_class c \
             JOIN pg_index i ON i.indexrelid = c.oid \
             WHERE c.relname = $1 \
               AND c.relnamespace = {namespace}"
        );
        let current = Self::vector_index_name(coll, self.halfvec);
        // Below `halfvec` the legacy name *is* the current one.
        let legacy = self.halfvec.then(|| Self::vector_index_name(coll, false));
        let sql = format!(
            "SELECT (SELECT dimension FROM {registry} WHERE collection_name = $1) \
                        AS dimension,
                    ({current_state}) AS current,
                    ({legacy_state}) AS legacy",
            registry = self.registry_sql(),
            current_state = state.replace("$1", "$2"),
            legacy_state = state.replace("$1", "$3"),
        );
        let mut values: Vec<sea_orm::Value> = vec![
            coll.into(),
            current.into(),
            legacy.unwrap_or_default().into(),
        ];
        values.extend(schema);
        let row = self
            .db
            .query_one_raw(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                sql,
                values,
            ))
            .await
            .inspect_err(|e| debug!("could not probe the vector index of {coll}: {e}"))
            .ok()??;
        let dimension: i32 = row.try_get("", "dimension").ok()?;
        Some(IndexProbe {
            indexable: Self::is_indexable_dimension(dimension.max(0) as usize, self.halfvec),
            current: row.try_get("", "current").ok()?,
            legacy: row.try_get("", "legacy").ok()?,
        })
    }

    /// Whether a search of `coll` must treat it as indexless because
    /// [`Self::check_vector_index`] found it without a usable index.
    ///
    /// Free while the finding is fresh. Once it is [`UNINDEXED_RECHECK`] old,
    /// the next search asks the catalog again — something else may have built
    /// the index meanwhile — and keeps the exact path only if it is still
    /// missing, or if the probe fails, which keeps the search correct.
    #[allow(clippy::expect_used, reason = "lock poison is unrecoverable")]
    async fn is_unindexed(&self, coll: &str) -> bool {
        // lock poison is unrecoverable
        let since = self
            .unindexed
            .read()
            .expect("unindexed cache lock")
            .get(coll)
            .copied();
        let Some(since) = since else {
            return false;
        };
        if since.elapsed() < UNINDEXED_RECHECK {
            return true;
        }
        // Restart the clock first, so concurrent searches keep the exact path
        // instead of all probing at once.
        self.mark_unindexed(coll);
        match self.probe_vector_index(coll).await {
            Some(p) if !p.indexable || p.current == Some(true) => {
                debug!("collection {coll} has its HNSW index now; searching it by the index");
                self.clear_unindexed(coll);
                false
            }
            _ => true,
        }
    }

    #[allow(clippy::expect_used, reason = "lock poison is unrecoverable")]
    fn mark_unindexed(&self, coll: &str) {
        // lock poison is unrecoverable
        self.unindexed
            .write()
            .expect("unindexed cache lock")
            .insert(coll.to_string(), std::time::Instant::now());
    }

    /// Called wherever this adapter has just made `coll`'s index valid, or
    /// learned that the table is gone.
    #[allow(clippy::expect_used, reason = "lock poison is unrecoverable")]
    fn clear_unindexed(&self, coll: &str) {
        // lock poison is unrecoverable
        self.unindexed
            .write()
            .expect("unindexed cache lock")
            .remove(coll);
    }

    /// Whether `coll` may be touched at all: always on `public`; on a
    /// pinned schema only when it is this schema's own collection (see
    /// [`Self::own_schema`]). A cache hit costs nothing; a miss is the
    /// `has_collection` round trip the retrievers and the indexer already make.
    async fn in_own_schema(
        &self,
        data_type: &str,
        field_name: &str,
        coll: &str,
    ) -> VectorDBResult<bool> {
        if self.own_schema.is_none() || self.is_known(coll) {
            return Ok(true);
        }
        self.has_collection(data_type, field_name).await
    }

    /// [`Self::in_own_schema`] as the error a missing table raises, worded so
    /// callers (and [`Self::forget_if_missing`]) treat it the same way.
    async fn require_own_collection(
        &self,
        data_type: &str,
        field_name: &str,
        coll: &str,
    ) -> VectorDBResult<()> {
        if self.in_own_schema(data_type, field_name, coll).await? {
            return Ok(());
        }
        Err(VectorDBError::StorageError(format!(
            "relation \"{coll}\" does not exist in this adapter's schema"
        )))
    }

    /// Whether `e` says `coll`'s table is gone; if so, evict it from the
    /// collection cache so the next `has_collection` asks the database.
    fn forget_if_missing(&self, coll: &str, e: &VectorDBError) -> bool {
        let msg = e.to_string();
        let missing = msg.contains("does not exist") && msg.contains(coll);
        if missing {
            self.forget(coll);
        }
        missing
    }

    /// The vector width `coll` is registered with in `_vector_collections`,
    /// read from the registry (not the cache) and cached; `None` when it has no
    /// row (a missing collection, whose callers keep their own answer for that).
    async fn registered_width(&self, coll: &str) -> VectorDBResult<Option<usize>> {
        let query = Query::select()
            .column(VColl::Dimension)
            .from(self.registry())
            .and_where(sea_orm::ExprTrait::eq(
                Expr::col(VColl::CollectionName),
                coll,
            ))
            .to_owned();
        let Some(row) = self
            .db
            .query_one_raw(self.build(&query))
            .await
            .map_err(|e| VectorDBError::StorageError(e.to_string()))?
        else {
            self.forget_width(coll);
            return Ok(None);
        };
        let width: i32 = row
            .try_get("", "dimension")
            .map_err(|e| VectorDBError::StorageError(e.to_string()))?;
        let width = usize::try_from(width).map_err(|_| {
            VectorDBError::StorageError(format!(
                "collection {coll} is registered with a negative dimension {width}"
            ))
        })?;
        self.remember_width(coll, width);
        Ok(Some(width))
    }

    #[allow(clippy::expect_used, reason = "lock poison is unrecoverable")]
    fn cached_width(&self, coll: &str) -> Option<usize> {
        // lock poison is unrecoverable
        self.widths
            .read()
            .expect("collection width cache lock")
            .get(coll)
            .copied()
    }

    #[allow(clippy::expect_used, reason = "lock poison is unrecoverable")]
    fn remember_width(&self, coll: &str, width: usize) {
        // lock poison is unrecoverable
        self.widths
            .write()
            .expect("collection width cache lock")
            .insert(coll.to_string(), width);
    }

    #[allow(clippy::expect_used, reason = "lock poison is unrecoverable")]
    fn forget_width(&self, coll: &str) {
        // lock poison is unrecoverable
        self.widths
            .write()
            .expect("collection width cache lock")
            .remove(coll);
    }

    /// `queries` cut for `coll` (Python's `query_for_collection`), or a
    /// refusal of a query the collection cannot take.
    ///
    /// Without this, pgvector answers a query of another width with its own
    /// `different vector dimensions` error once a row is compared, and with
    /// `[]` on an empty collection. Port of Python's
    /// `CollectionVectorLengthMismatchError`, raised whenever the length the
    /// collection is set to (its `VECTOR_COLLECTION_DIMENSIONS` entry, else
    /// the query's) is not the one it holds. A collection the setting names
    /// gets each query's first numbers, made unit length again; with the
    /// setting empty the queries are used as they are. A collection with no
    /// registry row is left to the caller's own missing-collection answer, its
    /// queries unchanged.
    ///
    /// `queries` are checked against one stored width, so a batch costs at
    /// most one registry read. The cached width is trusted whenever the cut
    /// against it succeeds; only when it fails is the registry row read again
    /// before refusing, because the collection may have been dropped and
    /// re-created at another width behind this adapter's back (a second
    /// adapter, the CLI, the Python SDK). The extra round trip is paid only on
    /// the error path. So a collection re-created elsewhere at another width
    /// is not noticed while the cached width still takes the queries: those
    /// get Postgres's own `different vector dimensions` error, and the new
    /// width is seen once this adapter is rebuilt (a restart) or a query
    /// disagrees with the cached one. The cache is not re-read on success.
    async fn queries_for<'q>(
        &self,
        coll: &str,
        queries: &[&'q [f32]],
    ) -> VectorDBResult<Vec<Cow<'q, [f32]>>> {
        let cut = |stored: usize| {
            queries
                .iter()
                .map(|q| self.collection_dimensions.query_for(coll, q, stored))
                .collect::<VectorDBResult<Vec<_>>>()
        };
        if let Some(Ok(queries)) = self.cached_width(coll).map(cut) {
            return Ok(queries);
        }
        match self.registered_width(coll).await? {
            Some(stored) => cut(stored),
            None => Ok(queries.iter().map(|q| Cow::Borrowed(*q)).collect()),
        }
    }

    /// [`Self::queries_for`] of one query.
    async fn query_for<'q>(&self, coll: &str, query: &'q [f32]) -> VectorDBResult<Cow<'q, [f32]>> {
        let mut cut = self.queries_for(coll, &[query]).await?;
        cut.pop().ok_or_else(|| {
            VectorDBError::StorageError(format!("collection {coll}: a query was lost while cut"))
        })
    }

    /// `points` cut for `coll` ([`CollectionDimensions::points_for`]), checked
    /// against the width the collection holds before anything is written.
    ///
    /// The width is the cached one whenever the cut against it succeeds, else
    /// the registry row, read again; the same cache rule, and the same blind
    /// spot for a collection re-created elsewhere, as [`Self::queries_for`]. A
    /// collection with no registry row is checked against the length it would
    /// be created at, and the write then gets the caller's own
    /// missing-collection answer.
    ///
    /// `raw` picks the rule for a batch that disagrees with itself: Python's
    /// `validate_raw_vector_points` text for `upsert_raw_vectors`
    /// ([`CollectionDimensions::points_for`]), a width refusal for
    /// `index_points` ([`CollectionDimensions::index_points_for`]).
    async fn points_for<'p>(
        &self,
        coll: &str,
        points: &'p [VectorPoint],
        raw: bool,
    ) -> VectorDBResult<Cow<'p, [VectorPoint]>> {
        let cut = |stored| {
            if raw {
                self.collection_dimensions.points_for(coll, points, stored)
            } else {
                self.collection_dimensions
                    .index_points_for(coll, points, stored)
            }
        };
        if let Some(Ok(points)) = self.cached_width(coll).map(cut) {
            return Ok(points);
        }
        let stored = match self.registered_width(coll).await? {
            Some(stored) => stored,
            None => self.collection_dimensions.create_length_for(coll, points),
        };
        cut(stored)
    }

    /// Returns the default vector dimension this adapter was configured with.
    pub fn dimension(&self) -> usize {
        self.dimension
    }

    /// The sea-orm connection (and therefore the pool) this adapter runs on.
    ///
    /// Exposed for diagnostics and for the teardown regression tests, which have
    /// to observe the pool's own `is_closed()` flag and check a connection out of
    /// *this* pool to exercise the in-flight case. Not an escape hatch for
    /// issuing graph queries — use the typed adapter methods for that.
    #[doc(hidden)]
    pub fn connection(&self) -> &DatabaseConnection {
        &self.db
    }
    // -- helpers ----------------------------------------------------------

    /// Build a SeaORM [`Statement`] from a `sea_query` query.
    fn build<S: sea_orm::StatementBuilder>(&self, query: &S) -> Statement {
        self.db.get_database_backend().build(query)
    }

    /// SQL reference to the relation `name` (a collection table or an index)
    /// in this adapter's own schema: `"<schema>"."<name>"` on a pinned schema
    /// (see [`Self::own_schema`]), and the bare `"<name>"` — byte-identical to
    /// the statements before qualification — on `public`.
    fn qualified(&self, name: &str) -> String {
        match &self.own_schema {
            Some(schema) => format!("{}.{}", quote_ident(schema), quote_ident(name)),
            None => format!("\"{name}\""),
        }
    }

    /// [`Self::qualified`] for `sea_query`.
    fn table_ref(&self, name: &str) -> TableRef {
        match &self.own_schema {
            Some(schema) => (Alias::new(schema.as_str()), Alias::new(name)).into_table_ref(),
            None => Alias::new(name).into_table_ref(),
        }
    }

    /// The `_vector_collections` registry, qualified like [`Self::table_ref`].
    fn registry(&self) -> TableRef {
        match &self.own_schema {
            Some(schema) => (Alias::new(schema.as_str()), VColl::Table).into_table_ref(),
            None => VColl::Table.into_table_ref(),
        }
    }

    /// The `_vector_collections` registry in raw SQL, as [`Self::registry`].
    fn registry_sql(&self) -> String {
        match &self.own_schema {
            Some(_) => self.qualified("_vector_collections"),
            None => "_vector_collections".to_string(),
        }
    }

    /// The `pg_class.relnamespace` an index probe filters on, and the bind
    /// value it needs as parameter `$param` (none when unpinned). Pinned, it
    /// is the own schema looked up *as data*, so a dropped schema matches no
    /// row instead of falling back to `public` as `current_schema()` would.
    fn namespace_filter(&self, param: usize) -> (String, Option<sea_orm::Value>) {
        match &self.own_schema {
            Some(schema) => (
                format!("(SELECT oid FROM pg_namespace WHERE nspname = ${param})"),
                Some(schema.clone().into()),
            ),
            None => ("current_schema()::regnamespace".to_string(), None),
        }
    }

    /// Build a validated table name from a `(data_type, field_name)` pair.
    ///
    /// Returns an error if the resulting name contains characters outside
    /// `[a-zA-Z0-9_]`, preventing SQL injection in dynamic DDL.
    fn collection_name(data_type: &str, field_name: &str) -> VectorDBResult<String> {
        let name = format!("{data_type}_{field_name}");
        Self::validate_identifier(&name)?;
        Ok(name)
    }

    /// Reject identifiers that could cause SQL-injection via dynamic DDL.
    fn validate_identifier(name: &str) -> VectorDBResult<()> {
        if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            return Err(VectorDBError::StorageError(format!(
                "Invalid identifier: {name}"
            )));
        }
        Ok(())
    }

    /// Name of the HNSW index over a collection's `vector` column.
    ///
    /// Derived from the collection name, which [`Self::validate_identifier`] has
    /// already restricted to `[A-Za-z0-9_]`, so it is safe to interpolate.
    ///
    /// Truncated to [`PG_MAX_IDENTIFIER_BYTES`] here, because Postgres would
    /// truncate it anyway when creating the index — and then
    /// [`Self::index_state`], which compares the name as *data* against
    /// `pg_class.relname`, would be looking for the untruncated string and never
    /// match. The consequences of that mismatch are not cosmetic: the backfill
    /// would re-issue `CREATE INDEX` and re-count it on every run, and an index
    /// left invalid by an interrupted build would report as absent, so it would
    /// never be dropped or rebuilt. Slicing bytes is safe because the name is
    /// ASCII by construction.
    ///
    /// Two collections whose names agree in their first 50 characters therefore
    /// collide on one index name. That is inherited from the collection names
    /// themselves — they are table names under the same limit — so it is not
    /// introduced here.
    ///
    /// `halfvec` picks which of the two index shapes is being named, and the
    /// names must differ because the *definitions* do: a `_halfvec_hnsw` built
    /// against the old full-precision ordering would never be used, and
    /// `CREATE INDEX IF NOT EXISTS` would see the name and leave it. On a
    /// pgvector older than [`HALFVEC_MIN_VERSION`] the name is the legacy
    /// `_vector_hnsw` — which is also exactly the index such a store already
    /// carries from before the half-precision change, so it is reused rather
    /// than rebuilt.
    fn vector_index_name(coll: &str, halfvec: bool) -> String {
        // `_halfvec_hnsw`: an expression index over `vector::halfvec(dim)`
        // (see [`Self::vector_index_ddl`]); the new name makes
        // `create_missing_vector_indexes` build it on stores that still carry
        // the full-precision `_vector_hnsw` index, which the halfvec-ordered
        // searches no longer use.
        Self::index_name(
            coll,
            if halfvec {
                HNSW_HALFVEC_SUFFIX
            } else {
                HNSW_VECTOR_SUFFIX
            },
        )
    }

    /// `coll` plus `suffix`, cut to [`PG_MAX_IDENTIFIER_BYTES`] by trimming the
    /// *collection* part — never the suffix.
    ///
    /// Appending first and truncating afterwards ate the suffix instead, and
    /// the two suffixes this adapter uses then met: at a 62-byte collection
    /// name both the HNSW and the GIN index came out as `coll + "_"`, and at 63
    /// bytes both came out as the table's own name. The consequences are
    /// silent, because `CREATE INDEX IF NOT EXISTS` only reports a *NOTICE*
    /// when the name is taken — the GIN membership index is simply never built,
    /// every filtered search scans, and `backfill_set_names_index` probing the
    /// same name finds the valid HNSW index, answers `Some(true)` and so
    /// `create_missing_vector_indexes` can never repair it. (At 63 bytes the
    /// name collides with the table, so neither index is ever built.)
    ///
    /// Reserving the suffix instead makes a collision between two *kinds* of
    /// index impossible by construction: each name ends in its own suffix.
    /// Slicing bytes is safe because [`Self::validate_identifier`] has already
    /// restricted the name to ASCII `[A-Za-z0-9_]`.
    fn index_name(coll: &str, suffix: &str) -> String {
        let mut name = coll.to_string();
        name.truncate(PG_MAX_IDENTIFIER_BYTES.saturating_sub(suffix.len()));
        name.push_str(suffix);
        name
    }

    /// `SET LOCAL` statements that make an ANN search actually return `top_k`
    /// rows, as one semicolon-separated string (one round trip).
    ///
    /// An HNSW index scan stops after `ef_search` tuples, so `ef_search` must be
    /// at least `top_k` or the `LIMIT` is silently unmet. Past
    /// [`HNSW_EF_SEARCH_MAX`] that lever runs out, and the only way left to
    /// guarantee `top_k` rows is to not use the index — which is the right
    /// trade at that size, since such a query is scanning most of the
    /// collection regardless.
    ///
    /// `indexless` — this collection's index is dropped for the rest of a
    /// bulk-load scope ([`Self::is_deferred`]) — takes the same exit, and that
    /// is the *only* form of the bulk-load contract that holds unconditionally.
    /// Phrasing the ordering in full precision ([`Self::candidate_order_expr`])
    /// stops the fp16 index from matching, but it does not stop *another* index
    /// from matching: a store upgraded from before the half-precision change
    /// still carries the legacy `<coll>_vector_hnsw` over `vector
    /// vector_cosine_ops`, and `ORDER BY vector <=> $1::vector` is exactly what
    /// that index serves (EXPLAIN on pgvector 0.8.2: `Index Scan using
    /// <coll>_vector_hnsw`). So a search inside a bulk load would be answered
    /// by an *approximate* scan over an index this adapter never built and does
    /// not maintain — the opposite of the "served by exact scan meanwhile"
    /// [`VectorDB::begin_bulk_load`] promises. Turning the index paths off for
    /// the statement cannot be defeated that way, whatever indexes the
    /// collection happens to carry. It costs nothing outside a bulk-load scope,
    /// because `indexless` is false there.
    ///
    /// The opposite steer, for an approximate search of a `dim`-dimensional
    /// collection whose vectors are stored out of line
    /// ([`Self::vectors_are_out_of_line`]): `enable_seqscan = off`, because the
    /// planner cannot see what the sequential scan reads and would otherwise
    /// pick it over the index for most collections below ~9 000 rows — at 6x
    /// the exact scan's cost, see [`INLINE_VECTOR_MAX_DIMENSION`]. It is a
    /// penalty, not a ban: the exact fallback of [`Self::candidate_select_sql`]
    /// has no other plan and still runs as a sequential scan. `halfvec` and
    /// `dim` must be the ones [`Self::candidate_order_expr`] was given.
    ///
    /// On top of that, everything [`Self::untuned_session_locals`] carries for a
    /// connection this adapter did not open.
    ///
    /// `None` when no setting is needed at all, which is the common case:
    /// `tuned_sessions` pools open every connection with
    /// `hnsw.ef_search = HNSW_EF_SEARCH_SESSION` (and the rest of the tuning)
    /// already, so an ANN search up to that `top_k` is one plain statement
    /// rather than `BEGIN; SET LOCAL …; SELECT; COMMIT`. An `indexless` search
    /// can never take that fast path — it always has settings to carry — and
    /// neither can an indexed out-of-line one, whose steer is worth far more
    /// than the transaction. Pure in `tuned_sessions` so the decision is
    /// testable without a server.
    fn ann_search_locals(
        tuned_sessions: bool,
        iterative_scan: bool,
        top_k: usize,
        dim: usize,
        halfvec: bool,
        indexless: bool,
    ) -> Option<String> {
        let mut locals: Vec<String> = Vec::new();
        if indexless || top_k > HNSW_EF_SEARCH_MAX {
            // `ef_search` is pointless here — there is no index scan left to
            // widen — so it is not also sent.
            locals.push(Self::exact_scan_locals().to_string());
        } else {
            if !tuned_sessions || top_k.saturating_mul(HNSW_EF_PER_K) > HNSW_EF_SEARCH_SESSION {
                let ef = top_k
                    .saturating_mul(HNSW_EF_PER_K)
                    .clamp(HNSW_EF_SEARCH_DEFAULT, HNSW_EF_SEARCH_MAX);
                locals.push(format!("SET LOCAL hnsw.ef_search = {ef}"));
            }
            if Self::ann_scan_is_approximate(dim, top_k, halfvec, indexless)
                && Self::vectors_are_out_of_line(dim)
            {
                locals.push(INDEX_STEER_LOCAL.to_string());
            }
        }
        locals.extend(
            Self::untuned_session_locals(tuned_sessions, iterative_scan)
                .iter()
                .map(|s| (*s).to_string()),
        );
        (!locals.is_empty()).then(|| locals.join("; "))
    }

    /// The `SET LOCAL` equivalents of the connection options [`Self::new`]
    /// applies to its own pool, for a connection it did not open.
    ///
    /// [`Self::from_connection`] has no hook to widen: the caller opened the
    /// connections, and in the single-shared-Postgres layout that caller is the
    /// relational store, so its `ConnectOptions` are not ours to change. A plain
    /// `SET` would be worse than nothing — it outlives the statement and leaks
    /// to whatever borrows that pooled connection next. So the settings ride
    /// along in the transaction the searches already open for `ef_search`, which
    /// is why this costs no extra round trip *and* no extra transaction: with
    /// `tuned_sessions == false`, [`Self::ann_search_locals`] can never return
    /// `None` anyway.
    ///
    /// Both have a named consequence when missing, which is why they are not
    /// left to the `new()` pool (the constructor's own comments measure them):
    ///
    /// - `hnsw.iterative_scan = relaxed_order`: without it an HNSW scan that
    ///   runs its beam dry before the `LIMIT` — dead tuples after deletes, or a
    ///   beam crowded with near-identical vectors — returns *fewer* than
    ///   `top_k` rows and says nothing, and the search then pays for the exact
    ///   fallback of [`Self::candidate_select_sql`] where resuming the scan
    ///   would have been enough.
    /// - `plan_cache_mode = force_custom_plan`: a generic plan cannot see the
    ///   `NodeSet` array of [`VectorDB::search_similar_filtered`], costs the GIN
    ///   prefilter blind and falls back to scanning every wide chunk row — 40 ms
    ///   p50 against the custom plan's 4.4 ms, measured on a 2k-of-14k-row
    ///   filter at 100k rows.
    ///
    /// Empty for `tuned_sessions`, where the pool's connection options already
    /// carry both and repeating them would cost the searches a transaction they
    /// do not otherwise need.
    ///
    /// `iterative_scan` is [`PgVectorFeatures::iterative_scan`] and is a hard
    /// gate, not a preference: below [`ITERATIVE_SCAN_MIN_VERSION`] that `SET
    /// LOCAL` is an error rather than a no-op, and it would take the search down
    /// with it. `plan_cache_mode` is core Postgres (12+), so it needs no gate —
    /// that is a statement about the setting, not a claim that 12 is the floor
    /// of a cognee Postgres deployment. The graph adapter's autovacuum
    /// migration needs 13 (`PgGraphAdapter`'s `GraphAutovacuum`), so a store
    /// with graph tables on it does.
    fn untuned_session_locals(
        tuned_sessions: bool,
        iterative_scan: bool,
    ) -> &'static [&'static str] {
        match (tuned_sessions, iterative_scan) {
            (true, _) => &[],
            (false, true) => &[ITERATIVE_SCAN_LOCAL, PLAN_CACHE_LOCAL],
            (false, false) => &[PLAN_CACHE_LOCAL],
        }
    }

    /// `SET LOCAL`s for [`VectorDB::search_similar_filtered`], which needs none
    /// of the ANN levers — it keeps the HNSW index out of the query on purpose —
    /// but is the very path `plan_cache_mode = force_custom_plan` exists for.
    ///
    /// `None` for this adapter's own pools, so the filtered search stays the
    /// single plain statement it is today.
    fn filtered_search_locals(tuned_sessions: bool) -> Option<String> {
        (!tuned_sessions).then(|| PLAN_CACHE_LOCAL.to_string())
    }

    /// [`Self::query_all_with_locals`] when `locals` is `Some`, else one plain
    /// statement.
    async fn query_all_maybe_locals(
        &self,
        locals: Option<String>,
        stmt: Statement,
    ) -> VectorDBResult<Vec<sea_orm::QueryResult>> {
        match locals {
            Some(locals) => self.query_all_with_locals(&locals, stmt).await,
            None => self
                .db
                .query_all_raw(stmt)
                .await
                .map_err(|e| VectorDBError::StorageError(e.to_string())),
        }
    }

    /// The `ORDER BY` expression an ANN similarity search selects candidates
    /// with, over `dim`-dimensional vectors at `top_k`, against the bound query
    /// vector `param` (`"$1"`, or a correlated column on the batch path).
    ///
    /// Half-precision **only where an HNSW index can actually be used**. The
    /// fp16 cast exists to match the `halfvec_cosine_ops` index; it costs ~0.1%
    /// of the distance, which is a fine trade against an approximate index but
    /// not against a path this adapter *declares exact*, where it would reorder
    /// rows at the `LIMIT` boundary for nothing. The outer `ORDER BY distance`
    /// does not repair that — it only re-sorts a candidate set already chosen.
    /// Four cases, and in all four the plain `vector <=> …` is no slower,
    /// because there is no *fp16* index to match:
    ///
    /// - `dim` past [`Self::is_indexable_dimension`]: pgvector cannot index a
    ///   collection that wide, so it is on the sequential scan `backends.md`
    ///   promises returns the true top k.
    /// - `top_k > HNSW_EF_SEARCH_MAX`: [`Self::ann_search_locals`] deliberately
    ///   returns [`Self::exact_scan_locals`] to guarantee the true top-k, which
    ///   an fp16 ordering would then quietly spoil at the boundary.
    /// - No `halfvec` type at all (pgvector below [`HALFVEC_MIN_VERSION`]),
    ///   where the index is the full-precision one and the cast would not even
    ///   parse.
    /// - `indexless`: this collection's index is dropped right now, for a
    ///   bulk-load scope this adapter opened ([`Self::is_deferred`]). That is
    ///   the case [`VectorDB::begin_bulk_load`] documents as "a hint, never a
    ///   semantic change … a backend that defers index maintenance serves
    ///   searches by exact scan meanwhile" — so the scan has to *be* exact, and
    ///   an fp16 candidate order would make entering a bulk load reorder rows
    ///   at the `LIMIT` boundary, which is precisely what that contract
    ///   forbids. The flag costs one uncontended in-memory mutex (the
    ///   per-collection state `upsert_points` already reads on every batch), not
    ///   a round trip.
    ///
    /// The expression alone is **not** enough for that last case, and this is
    /// the half that is easy to get wrong: `vector <=> $1::vector` is the
    /// ordering the *legacy* `<coll>_vector_hnsw` index serves, so on a store
    /// upgraded from before the half-precision change an indexless search would
    /// be answered by an approximate scan over an index this adapter neither
    /// built nor maintains. The exactness therefore comes from
    /// [`Self::ann_search_locals`] turning the index paths off for the
    /// statement; this expression's job is only to not *add* an error on top.
    ///
    /// `indexless` is also true for a collection found without a usable index:
    /// a `create_collection` whose best-effort `CREATE INDEX` failed, or a
    /// collection created before this adapter indexed its width, found on the
    /// first `has_collection` ([`Self::check_vector_index`]). That matters
    /// beyond the boundary effect: a sequential scan ordered in fp16 casts every
    /// stored vector on every search, 6x the exact scan's cost at 3072-d.
    /// Residual, still not covered: such a collection that a search reaches
    /// without that first `has_collection` is still ordered in fp16 —
    /// correct up to the ~0.1% boundary effect, and
    /// `create_missing_vector_indexes` is the documented repair.
    fn candidate_order_expr(
        param: &str,
        dim: usize,
        top_k: usize,
        halfvec: bool,
        indexless: bool,
    ) -> String {
        if halfvec && Self::ann_scan_is_approximate(dim, top_k, halfvec, indexless) {
            format!("vector::halfvec({dim}) <=> {param}::halfvec({dim})")
        } else {
            format!("vector <=> {param}::vector")
        }
    }

    /// Whether a `dim`-dimensional collection gets an HNSW index at all, on a
    /// pgvector that does (`halfvec`) or does not have the `halfvec` type —
    /// the single gate every path reads, so index creation, the candidate
    /// ordering and the bulk-load branches can never disagree about it.
    ///
    /// The two ceilings are pgvector's own: [`HALFVEC_INDEX_MAX_DIMENSION`]
    /// for the half-precision expression index, [`VECTOR_INDEX_MAX_DIMENSION`]
    /// for the full-precision one an older pgvector gets instead. Keeping this
    /// one predicate is what makes moving either a one-line change instead of a
    /// search for the gate that was missed: an unindexed collection ordered in
    /// fp16 would silently reorder rows at the `LIMIT` boundary, and an indexed
    /// one ordered in fp32 would silently stop using its index. `halfvec` must
    /// be the adapter's own [`Self::halfvec`], the same value the index DDL
    /// and the ordering read.
    const fn is_indexable_dimension(dim: usize, halfvec: bool) -> bool {
        dim <= VECTOR_INDEX_MAX_DIMENSION || (halfvec && dim <= HALFVEC_INDEX_MAX_DIMENSION)
    }

    /// Whether the planner can see what scanning a `dim`-dimensional collection
    /// costs. False once the vectors no longer fit in their heap rows — see
    /// [`INLINE_VECTOR_MAX_DIMENSION`] for what it then gets wrong.
    const fn vectors_are_out_of_line(dim: usize) -> bool {
        dim > INLINE_VECTOR_MAX_DIMENSION
    }

    /// Whether an ANN search over `dim`-dimensional vectors at `top_k` may be
    /// answered by an HNSW index scan — i.e. is *approximate*, and so may come
    /// back short (see [`Self::candidate_select_sql`]).
    ///
    /// The one predicate for that question: [`Self::candidate_order_expr`]
    /// orders in fp16 exactly when this holds *and* the server has `halfvec`,
    /// and the short-answer guard applies exactly when this holds (on a
    /// pre-`halfvec` server too, whose legacy full-precision index is just as
    /// approximate). [`Self::ann_search_locals`] is a superset of the exact
    /// side, not a mirror of it: it forces the exact scan for `indexless` and
    /// `top_k` above [`HNSW_EF_SEARCH_MAX`], and needs no dimension check for
    /// that because a collection too wide to index has no index for a setting
    /// to turn off.
    const fn ann_scan_is_approximate(
        dim: usize,
        top_k: usize,
        halfvec: bool,
        indexless: bool,
    ) -> bool {
        !indexless && Self::is_indexable_dimension(dim, halfvec) && top_k <= HNSW_EF_SEARCH_MAX
    }

    /// The candidate rows of one similarity search: `(id, distance, metadata,
    /// exact_fallback)` for at most `top_k` rows of `coll` nearest `query` (a
    /// vector-typed SQL expression — `$1::vector`, or the LATERAL `q.vec`) by
    /// `order`. The caller re-sorts them. `exact_fallback` is true on the rows
    /// the exact fallback below produced, so the caller can record that it ran.
    ///
    /// With `guard_short`, an index scan that returns **fewer than `top_k`
    /// rows** is thrown away and the same `top_k` is answered by the exact
    /// scan instead, inside the same statement. An HNSW scan can come back
    /// short however wide `hnsw.ef_search` is and with `hnsw.iterative_scan`
    /// on, because it can only return elements reachable from the entry point,
    /// and the graph over near-duplicate vectors is not always connected:
    /// candidates at a cosine distance that rounds to exactly 0 fill each
    /// other's neighbour lists and can close into a component with no edge
    /// out. A query that descends into one is trapped there — measured on
    /// pgvector 0.8.7, 5 000 clustered 8-d rows, top-100: 49 rows (an element
    /// and its `2 * m = 48` layer-0 neighbours) at **every** `ef_search` from
    /// 40 to 1 000, with the iterative scan off, `strict_order` and
    /// `relaxed_order`, and with `hnsw.max_scan_tuples` raised to 1M. The
    /// iterative scan cannot help: it resumes from candidates the first pass
    /// *discarded*, and a closed component that fits in the beam discards
    /// nothing. Whether the graph closes such a component depends on the
    /// random element levels and on how concurrent inserts interleave, which
    /// is why this surfaced as a CI failure on one runner image and not
    /// another. The fp16 index has a second, deterministic blind spot: a
    /// vector whose components all underflow `halfvec` (below ~3e-8) is
    /// zero-norm *in the index*, so it is not stored, while its full-precision
    /// distance is perfectly valid.
    ///
    /// Short is the only signal that is both cheap and sound: when the
    /// collection really holds fewer than `top_k` searchable rows the exact
    /// scan is over a table that small, and otherwise a short answer is wrong
    /// by definition. The fallback is gated on an `InitPlan`, which Postgres
    /// runs as a one-time filter — re-evaluated per outer row on the LATERAL
    /// path — so on a full answer the sequential scan is never started
    /// (EXPLAIN ANALYZE: `Seq Scan … (never executed)`) and the healthy path
    /// costs one materialised `count(*)` over at most `top_k` rows.
    ///
    /// Two deliberate choices about vectors without a direction:
    ///
    /// - **A zero-norm query** (`vector_norm(query) = 0`: an empty query string
    ///   under a real provider, `MOCK_EMBEDDING=zero`) never falls back. Every
    ///   distance is `NaN`, so the exact scan could rank nothing and would only
    ///   cost a full scan; the index answer stands, exactly as it did before
    ///   this fallback existed (on pgvector 0.8.7 that is up to `top_k` rows,
    ///   all at a `NaN` distance — the HNSW walk does not stop on `NaN`
    ///   distances).
    /// - **Zero-norm or `NULL` stored vectors** are *kept* by the fallback,
    ///   last, with a `NaN` / `NULL` distance: the fallback's answer is the
    ///   exact scan's answer, the same one a collection too small for the
    ///   planner to use the index, an indexless bulk load, or a `top_k` above
    ///   [`HNSW_EF_SEARCH_MAX`] already gives. Dropping them here only would
    ///   make the rows a search can see depend on the plan once more, which is
    ///   the bug class this fallback removes. The cost: a collection whose
    ///   searchable rows number fewer than `top_k` pays the exact scan on every
    ///   search — counted on the span by [`Self::record_exact_fallbacks`].
    ///
    /// The fallback orders by `{NAN_LAST}, distance` rather than by `vector <=>
    /// query` alone, so that no HNSW index — the fp16 one or a legacy
    /// `vector_cosine_ops` one — can match it whatever the session settings
    /// are (an ordering that leads with a boolean is not one an index serves):
    /// it is exact by construction. It sorts real distances, then `NaN`, then
    /// `NULL` — the order the ascending distance of the exact path gives.
    ///
    /// Without `guard_short` (an exact scan already) this is the plain
    /// `ORDER BY … LIMIT`, and the exact branch would only scan the table a
    /// second time.
    fn candidate_select_sql(
        table: &str,
        query: &str,
        order: &str,
        top_k: usize,
        guard_short: bool,
    ) -> String {
        // `top_k` is a `usize` interpolated as a literal (see `search_similar`
        // for why it is not a bind parameter), so it carries no injection risk.
        let limit = i64::try_from(top_k).unwrap_or(i64::MAX);
        // The native cosine distance (lower = closer), selected as is — the
        // `VectorDB` score, as Python's adapter returns it.
        let scored = format!("SELECT id, vector <=> {query} AS distance, metadata FROM {table}");
        if !guard_short {
            return format!(
                "SELECT id, distance, metadata, false AS exact_fallback FROM \
                 ({scored} ORDER BY {order} LIMIT {limit}) c"
            );
        }
        format!(
            r#"WITH ann AS MATERIALIZED ({scored} ORDER BY {order} LIMIT {limit}),
                    short AS (SELECT count(*) < {limit} AND vector_norm({query}) > 0 AS s FROM ann)
               SELECT id, distance, metadata, false AS exact_fallback
                 FROM ann WHERE NOT (SELECT s FROM short)
               UNION ALL
               (SELECT id, distance, metadata, true AS exact_fallback
                  FROM ({scored} WHERE (SELECT s FROM short)) e
                 ORDER BY {NAN_LAST}, distance LIMIT {limit})"#
        )
    }

    /// `SET LOCAL` statements that force an exact scan, for the paths whose
    /// correctness depends on it.
    fn exact_scan_locals() -> &'static str {
        "SET LOCAL enable_indexscan = off; SET LOCAL enable_bitmapscan = off"
    }

    /// Run `stmt` in a transaction with `locals` applied first.
    ///
    /// The transaction is what makes `SET LOCAL` mean anything — outside one it
    /// is a no-op with a warning — and it scopes the settings to this statement
    /// so they cannot leak to the next borrower of a pooled connection. `locals`
    /// goes over the simple-query protocol, so several `SET LOCAL`s cost one
    /// round trip rather than one each.
    async fn query_all_with_locals(
        &self,
        locals: &str,
        stmt: Statement,
    ) -> VectorDBResult<Vec<sea_orm::QueryResult>> {
        let txn = self
            .db
            .begin()
            .await
            .map_err(|e| VectorDBError::StorageError(e.to_string()))?;
        txn.execute_unprepared(locals)
            .await
            .map_err(|e| VectorDBError::StorageError(e.to_string()))?;
        let rows = txn
            .query_all_raw(stmt)
            .await
            .map_err(|e| VectorDBError::StorageError(e.to_string()))?;
        txn.commit()
            .await
            .map_err(|e| VectorDBError::StorageError(e.to_string()))?;
        Ok(rows)
    }

    /// Create the HNSW index over `coll`'s `vector` column, if the collection is
    /// narrow enough to index.
    ///
    /// The opclass is a cosine one because every search site orders by the
    /// cosine operator `<=>`; an opclass that does not match the operator *and
    /// the expression* in the `ORDER BY` is simply never used by the planner,
    /// which would leave the sequential scan in place while looking like it had
    /// been fixed. `halfvec` picks which pair — `halfvec_cosine_ops` over
    /// `vector::halfvec(n)`, or `vector_cosine_ops` over the column — and must
    /// be the caller's `self.halfvec`, so that the index and the searches agree.
    ///
    /// `concurrently` builds without taking a write lock, at the cost of not
    /// being runnable inside a transaction. Pass `false` from
    /// [`VectorDB::create_collection`], where the table is empty and the lock is
    /// free; pass `true` from [`Self::create_missing_vector_indexes`], which
    /// backfills tables that already hold rows and may be serving traffic.
    async fn create_vector_index(
        db: &DatabaseConnection,
        tuning: &PgVectorTuning,
        coll: &str,
        table: &str,
        dimension: usize,
        concurrently: bool,
        halfvec: bool,
    ) -> VectorDBResult<bool> {
        if !Self::is_indexable_dimension(dimension, halfvec) {
            debug!(
                "collection {coll} is {dimension}-dimensional, wider than pgvector can \
                 index here (halfvec: {halfvec}) — keeping the exact scan"
            );
            return Ok(false);
        }

        let index = Self::vector_index_name(coll, halfvec);
        let ddl = Self::vector_index_ddl(tuning, coll, table, dimension, concurrently, halfvec);

        db.execute_unprepared(&ddl)
            .await
            .map_err(|e| VectorDBError::StorageError(e.to_string()))?;

        // "ensured", not "created": the statement carries `IF NOT EXISTS`, so it
        // is a no-op when the index is already there — including when two
        // backfills race — and claiming a creation would misreport that.
        debug!("ensured HNSW index {index} on {coll} (dim={dimension})");
        Ok(true)
    }

    /// Name of the GIN index over `cognee_vector_set_names(metadata)`,
    /// trimmed like [`Self::vector_index_name`] — see [`Self::index_name`] for
    /// why the suffix is the part that must survive.
    fn set_names_index_name(coll: &str) -> String {
        Self::index_name(coll, SET_NAMES_SUFFIX)
    }

    /// `CREATE INDEX` for `coll`'s NodeSet-membership GIN index.
    /// `table` is `coll`'s table as SQL (see [`Self::qualified`]). The index
    /// name stays bare: Postgres creates an index in its table's schema.
    fn set_names_index_ddl(coll: &str, table: &str, concurrently: bool) -> String {
        let index = Self::set_names_index_name(coll);
        let concurrent_kw = if concurrently { " CONCURRENTLY" } else { "" };
        format!(
            r#"CREATE INDEX{concurrent_kw} IF NOT EXISTS "{index}"
               ON {table} USING gin (cognee_vector_set_names(metadata))"#
        )
    }

    /// `CREATE INDEX` for `coll`'s HNSW index (see [`Self::create_vector_index`]).
    ///
    /// The index is over `vector::halfvec(dimension)` — half-precision copies
    /// of the stored vectors — while the column keeps its `vector` type (the
    /// schema the Python SDK reads and writes). Searches order by the same
    /// expression to use it and score with the full-precision distance, then
    /// re-sort, so only candidate selection sees fp16 (~0.1% of the distance).
    /// Measured on a 209k-row 384-d EdgeType index: 233 MB vs 408 MB and
    /// ~25% faster top-100 scans.
    ///
    /// `halfvec = false` — a `vector` extension older than
    /// [`HALFVEC_MIN_VERSION`], where the type does not exist — builds the
    /// full-precision index under the legacy `_vector_hnsw` name instead, which
    /// is what [`Self::candidate_order_expr`] orders by on that version.
    fn vector_index_ddl(
        tuning: &PgVectorTuning,
        coll: &str,
        table: &str,
        dimension: usize,
        concurrently: bool,
        halfvec: bool,
    ) -> String {
        let index = Self::vector_index_name(coll, halfvec);
        let concurrent_kw = if concurrently { " CONCURRENTLY" } else { "" };
        // Without `halfvec` (pgvector < 0.7) the half-precision cast does not
        // even parse, so the index goes over the column itself with
        // `vector_cosine_ops` — matching the `vector <=> $1::vector` ordering
        // the searches use on that version.
        let column = if halfvec {
            format!("(vector::halfvec({dimension})) halfvec_cosine_ops")
        } else {
            "vector vector_cosine_ops".to_string()
        };
        format!(
            r#"CREATE INDEX{concurrent_kw} IF NOT EXISTS "{index}"
               ON {table} USING hnsw ({column})
               WITH (m = {m}, ef_construction = {ef})"#,
            m = tuning.hnsw_m,
            ef = tuning.hnsw_ef_construction,
        )
    }

    /// State of the index named `index`: `None` if it does not exist, else
    /// whether Postgres considers it valid.
    ///
    /// Validity is the part that matters for the backfill. A `CREATE INDEX
    /// CONCURRENTLY` that fails or is interrupted leaves the index in place but
    /// marked invalid; the planner ignores an invalid index, and
    /// `CREATE INDEX ... IF NOT EXISTS` sees the *name* and does nothing — so a
    /// presence-only check would skip it on every subsequent run and the
    /// collection would keep its sequential scan forever, while looking indexed.
    /// The caller drops an invalid index and rebuilds it.
    ///
    /// Matches on `pg_class.relname`, which compares the name as *data*. The
    /// obvious alternative, `to_regclass($1)`, parses its argument as an SQL
    /// identifier and case-folds an unquoted one, so it would look for
    /// `idx_f_vector_hnsw` and never match the `"Idx_f_vector_hnsw"` that was
    /// actually created — collection names carry their case, coming from a
    /// `data_type` like `DocumentChunk`.
    ///
    /// Restricted to `current_schema()` on an unpinned adapter, because
    /// `relname` alone matches across every schema in the database while an
    /// unpinned adapter's other statements are unqualified and so
    /// `search_path`-relative. Without the filter, two cognee
    /// installs in one database (the shared single-database deployment) would
    /// interfere: schema A's valid index would make this report `Some(true)` for
    /// schema B, leaving B on the sequential scan — and worse, an *invalid*
    /// index in A would report `Some(false)`, so the caller's unqualified
    /// `DROP INDEX` would resolve through `search_path` and drop B's valid one.
    /// `current_schema()` is the first entry of `search_path`, which is exactly
    /// what the unqualified DDL resolves to, so probe and DDL agree.
    ///
    /// A pinned adapter schema-qualifies its statements instead, so there the
    /// filter is the pinned schema by name (see [`Self::namespace_filter`]),
    /// matching the qualified `DROP INDEX`; probe and DDL agree the same way.
    async fn index_state(&self, index: &str) -> VectorDBResult<Option<bool>> {
        let (namespace, schema) = self.namespace_filter(2);
        let mut values: Vec<sea_orm::Value> = vec![index.into()];
        values.extend(schema);
        Self::index_state_in(&self.db, &namespace, values).await
    }

    /// [`Self::index_state`] as an unpinned adapter answers it, for tests.
    #[cfg(test)]
    async fn vector_index_state(
        db: &DatabaseConnection,
        index: &str,
    ) -> VectorDBResult<Option<bool>> {
        Self::index_state_in(db, "current_schema()::regnamespace", vec![index.into()]).await
    }

    async fn index_state_in(
        db: &DatabaseConnection,
        namespace: &str,
        values: Vec<sea_orm::Value>,
    ) -> VectorDBResult<Option<bool>> {
        let row = db
            .query_one_raw(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                format!(
                    "SELECT i.indisvalid AS valid
                       FROM pg_class c
                       JOIN pg_index i ON i.indexrelid = c.oid
                      WHERE c.relname = $1
                        AND c.relnamespace = {namespace}"
                ),
                values,
            ))
            .await
            .map_err(|e| VectorDBError::StorageError(e.to_string()))?;

        match row {
            Some(row) => row
                .try_get::<bool>("", "valid")
                .map(Some)
                .map_err(|e| VectorDBError::StorageError(e.to_string())),
            None => Ok(None),
        }
    }

    /// Build the HNSW index on every registered collection that does not have
    /// one yet, and report how many were created.
    ///
    /// [`VectorDB::create_collection`] indexes new collections, but it guards on
    /// `has_collection`, so it never runs for a collection that already exists.
    /// Every collection created before this change therefore still has only its
    /// btree primary key, and stays on the sequential scan until this runs once.
    ///
    /// Uses `CREATE INDEX CONCURRENTLY`, so it does not block writes and cannot
    /// be called inside a transaction — which is also why it is not a migration.
    /// Idempotent and safe to call on every startup, but building an HNSW index
    /// over a large collection is expensive, so the caller decides when.
    ///
    /// The returned count is indexes this call actually built: collections that
    /// already had one, and collections wider than pgvector can index
    /// ([`Self::is_indexable_dimension`]),
    /// are skipped and not counted.
    ///
    /// A collection that fails is logged and skipped rather than aborting the
    /// run, so one bad entry cannot leave every collection after it unindexed.
    /// That is reachable without any corruption: `delete_collection` drops the
    /// table before deleting its bookkeeping row and not in one transaction, so
    /// an interrupted delete leaves an orphan row whose `CREATE INDEX` fails
    /// with `relation does not exist`.
    pub async fn create_missing_vector_indexes(&self) -> VectorDBResult<VectorIndexBackfill> {
        let query = Query::select()
            .columns([VColl::CollectionName, VColl::Dimension])
            .from(self.registry())
            .to_owned();

        let rows = self
            .db
            .query_all_raw(self.build(&query))
            .await
            .map_err(|e| VectorDBError::StorageError(e.to_string()))?;

        let mut report = VectorIndexBackfill::default();
        for row in &rows {
            // Skip a malformed bookkeeping row rather than propagating, so one
            // bad entry cannot leave every collection after it unindexed —
            // that is what this method's contract promises, and returning
            // `Err` here broke it.
            let coll: String = match row.try_get("", "collection_name") {
                Ok(coll) => coll,
                Err(e) => {
                    warn!(
                        "could not read a collection name from vector_collections, skipping that row: {e}"
                    );
                    report.failed += 1;
                    continue;
                }
            };
            let dimension: i32 = match row.try_get("", "dimension") {
                Ok(dim) => dim,
                Err(e) => {
                    warn!("could not read the dimension for collection {coll}, skipping it: {e}");
                    report.failed += 1;
                    continue;
                }
            };

            // A row in the bookkeeping table came from `create_collection`, which
            // validated the name before creating the table — but re-validate
            // rather than trust the table, since this name is interpolated into
            // DDL and the table is reachable by anything with the connection.
            if let Err(e) = Self::validate_identifier(&coll) {
                warn!("collection name {coll} is not a safe identifier, skipping it: {e}");
                report.failed += 1;
                continue;
            }

            // The NodeSet-membership GIN index (collections created before it
            // existed have none). Independent of the HNSW index below: it
            // applies at any dimension.
            self.backfill_set_names_index(&coll, &mut report).await;

            // Check first rather than leaning on `IF NOT EXISTS`, so the count
            // reports work actually done and an already-indexed collection is
            // not handed a redundant CONCURRENTLY build.
            let index = Self::vector_index_name(&coll, self.halfvec);
            let state = match self.index_state(&index).await {
                Ok(state) => state,
                Err(e) => {
                    warn!("could not read index state for collection {coll}, skipping it: {e}");
                    report.failed += 1;
                    continue;
                }
            };

            if state == Some(true) {
                self.clear_unindexed(&coll);
                self.drop_legacy_vector_index(&coll, &index, &mut report)
                    .await;
                continue;
            }

            // `Some(false)` is an index left behind by an interrupted
            // CONCURRENTLY build. `IF NOT EXISTS` would refuse to replace it, so
            // drop it and rebuild — otherwise this collection can never become
            // indexed.
            if state == Some(false) {
                debug!("dropping invalid index {index} left by a failed build, rebuilding");
                if let Err(e) = self
                    .db
                    .execute_unprepared(&format!(
                        "DROP INDEX CONCURRENTLY {}",
                        self.qualified(&index)
                    ))
                    .await
                {
                    warn!("could not drop invalid index {index}, skipping {coll}: {e}");
                    report.failed += 1;
                    continue;
                }
            }

            match Self::create_vector_index(
                &self.db,
                &self.tuning,
                &coll,
                &self.qualified(&coll),
                dimension.max(0) as usize,
                true,
                self.halfvec,
            )
            .await
            {
                Ok(true) => {
                    report.built += 1;
                    // `CONCURRENTLY` has validated it by the time it returns.
                    self.clear_unindexed(&coll);
                    self.drop_legacy_vector_index(&coll, &index, &mut report)
                        .await;
                }
                Ok(false) => {}
                Err(e) => {
                    warn!("could not index collection {coll}, skipping it: {e}");
                    report.failed += 1;
                }
            }
        }

        Ok(report)
    }

    /// Drop `coll`'s legacy full-precision `<coll>_vector_hnsw` index, now that
    /// `halfvec_index` is confirmed to be its usable one.
    ///
    /// # Why the backfill is where this belongs
    /// Every store created before the half-precision change carries
    /// `<coll>_vector_hnsw` over `vector vector_cosine_ops` — that is what
    /// `create_collection` built — and the halfvec index arrives under a new
    /// name, so nothing has ever removed the old one. Left in place it is not
    /// merely wasteful: it is still maintained, so every upsert pays *two* HNSW
    /// inserts, and a bulk-load scope that drops `<coll>_halfvec_hnsw` keeps
    /// maintaining the legacy one row by row — which is the entire cost the
    /// scope exists to avoid.
    ///
    /// The bulk-load drop path deliberately does **not** do this. It would be
    /// permanent: the end-of-load build rebuilds only this adapter's own index
    /// shape ([`Self::vector_index_ddl`] at `self.halfvec`), so dropping an
    /// index it never created would remove it with nothing to put it back — a
    /// one-way change to the store's shape, made by something the trait
    /// documents as "a hint, never a semantic change". Here it is the
    /// operator's explicit `vector-reindex`, and the new index is already
    /// verified present. Correctness never depended on it either way:
    /// [`Self::ann_search_locals`] keeps an indexless search off *every* index.
    ///
    /// # Why it is gated on `self.halfvec`
    /// Below [`HALFVEC_MIN_VERSION`] `<coll>_vector_hnsw` is not a leftover —
    /// it is the name [`Self::vector_index_name`] gives the *active* index, and
    /// dropping it would un-index the collection the backfill was asked to
    /// index. The name check is the same invariant from the other side, and
    /// `index_name_tests` pins that the two suffixes can never collide.
    ///
    /// A failed drop is logged and not counted in
    /// [`VectorIndexBackfill::failed`]: that count decides `vector-reindex`'s
    /// exit status and means "a collection has no index", which is not true
    /// here — the new index is valid and the collection is fully served. The
    /// drop is retried by the next pass.
    async fn drop_legacy_vector_index(
        &self,
        coll: &str,
        halfvec_index: &str,
        report: &mut VectorIndexBackfill,
    ) {
        if !self.halfvec {
            return;
        }
        let legacy = Self::vector_index_name(coll, false);
        if legacy == halfvec_index {
            return;
        }
        match self.index_state(&legacy).await {
            // Nothing there (the usual case for a store created after the
            // change), so nothing to reclaim.
            Ok(None) => return,
            Ok(Some(_)) => {}
            Err(e) => {
                warn!("could not read the state of {legacy} on {coll}, leaving it: {e}");
                return;
            }
        }
        // Re-read the new index immediately before the drop rather than trusting
        // the caller's earlier probe: `create_vector_index` reports "ensured"
        // through `IF NOT EXISTS`, and this is the one operation here that
        // cannot be undone, so it pays for its own round trip.
        match self.index_state(halfvec_index).await {
            Ok(Some(true)) => {}
            other => {
                warn!(
                    "not dropping {legacy} on {coll}: {halfvec_index} is not a valid \
                     index right now ({other:?})"
                );
                return;
            }
        }
        match self
            .db
            .execute_unprepared(&format!(
                "DROP INDEX CONCURRENTLY IF EXISTS {}",
                self.qualified(&legacy)
            ))
            .await
        {
            Ok(_) => {
                report.dropped += 1;
                debug!(
                    "dropped the superseded full-precision index {legacy} on {coll} \
                     ({halfvec_index} is valid)"
                );
            }
            Err(e) => warn!("could not drop the superseded index {legacy} on {coll}: {e}"),
        }
    }

    /// Build `coll`'s NodeSet-membership GIN index if it is missing or was
    /// left invalid, the way the HNSW backfill does (`CONCURRENTLY`, logged and
    /// counted as failed rather than aborting the run).
    async fn backfill_set_names_index(&self, coll: &str, report: &mut VectorIndexBackfill) {
        let index = Self::set_names_index_name(coll);
        let state = match self.index_state(&index).await {
            Ok(state) => state,
            Err(e) => {
                warn!("could not read the state of {index}, skipping it: {e}");
                report.failed += 1;
                return;
            }
        };
        if state == Some(true) {
            return;
        }
        if state == Some(false)
            && let Err(e) = self
                .db
                .execute_unprepared(&format!(
                    "DROP INDEX CONCURRENTLY {}",
                    self.qualified(&index)
                ))
                .await
        {
            warn!("could not drop invalid index {index}, skipping it: {e}");
            report.failed += 1;
            return;
        }
        match self
            .db
            .execute_unprepared(&Self::set_names_index_ddl(
                coll,
                &self.qualified(coll),
                true,
            ))
            .await
        {
            Ok(_) => report.built += 1,
            Err(e) => {
                warn!("could not build {index}: {e}");
                report.failed += 1;
            }
        }
    }

    /// Format a vector as pgvector text literal: `[1.0,2.0,3.0]`
    fn format_vector(v: &[f32]) -> String {
        let inner: String = v
            .iter()
            .map(|x| x.to_string())
            .collect::<Vec<_>>()
            .join(",");
        format!("[{inner}]")
    }

    /// Batched upsert shared by [`VectorDB::index_points`] (`merge_membership`)
    /// and [`VectorDB::upsert_raw_vectors`] (verbatim replace).
    ///
    /// One multi-row `INSERT … ON CONFLICT` per [`WRITE_BATCH`] points, with
    /// the vector bound as a binary `real[]` (cast to `vector`) rather than a
    /// formatted text literal. With `merge_membership` the stored row's
    /// dataset membership is unioned in server-side ([`MERGED_METADATA`]), so
    /// the per-batch read-before-write of the old path is gone.
    ///
    /// A conflicting row is only rewritten when its vector or metadata
    /// actually changes: a no-op update still writes a new heap tuple *and*
    /// a new HNSW entry (an index insert is the single most expensive part of
    /// an upsert), and cognify re-indexes every recurring point.
    ///
    /// Duplicate ids in one call are folded in input order first — one
    /// statement cannot touch the same `ON CONFLICT` target twice (Postgres
    /// aborts it with "ON CONFLICT DO UPDATE command cannot affect row a
    /// second time") — through the same [`crate::models::dedup_points_by_id_cow`]
    /// / [`crate::models::dedup_points_by_id_last_wins_cow`] helpers the LanceDB
    /// adapter uses, so the outcome equals applying the points one by one.
    async fn upsert_points(
        &self,
        coll: &str,
        points: &[VectorPoint],
        merge_membership: bool,
    ) -> VectorDBResult<()> {
        // The shared in-batch fold (`crate::models`), which the LanceDB
        // adapter uses too: one point per distinct id, first-appearance order,
        // last occurrence winning, with `index_points` additionally unioning
        // the duplicates' dataset membership. It runs here, before the
        // rebuild decision and before `write_points` batches, so the row
        // counts the decision is made on are the rows actually written and an
        // id repeated across a batch boundary is still written exactly once.
        // Borrowed when no id repeats, so the common input is not copied.
        let points: &[VectorPoint] = &if merge_membership {
            dedup_points_by_id_cow(points)
        } else {
            dedup_points_by_id_last_wins_cow(points)
        };

        let dimension = points.first().map_or(0, |p| p.vector.len());
        self.note_bulk_write(coll);
        if Self::is_indexable_dimension(dimension, self.halfvec) && self.is_deferred(coll) {
            // Index dropped for the rest of this bulk load.
            return self
                .write_points_concurrently(coll, points, merge_membership)
                .await;
        }
        if Self::is_indexable_dimension(dimension, self.halfvec)
            && self.bulk.lock().map(|b| b.depth > 0).unwrap_or(false)
        {
            let index = Self::vector_index_name(coll, self.halfvec);
            if self.index_state(&index).await? == Some(true) {
                let incoming = i64::try_from(points.len()).unwrap_or(i64::MAX);
                // The live row count is read at most a handful of times per
                // collection per load, not once per batch: most batches are
                // decided from the last count plus what has been written
                // since, and only the band where that is ambiguous pays for a
                // fresh `count(*)`.
                let mut reached = self.bulk_should_defer(coll, incoming, dimension);
                if reached == Some(BulkDefer::Recount) {
                    reached = self.bulk_recount(coll, incoming, dimension).await?;
                }
                if reached == Some(BulkDefer::Yes) {
                    self.db
                        .execute_unprepared(&format!(
                            "DROP INDEX IF EXISTS {}",
                            self.qualified(&index)
                        ))
                        .await
                        .map_err(|e| VectorDBError::StorageError(e.to_string()))?;
                    debug!("bulk load: dropped HNSW index on {coll} until the load ends");
                }
                return self
                    .write_points_concurrently(coll, points, merge_membership)
                    .await;
            }
        }
        if points.len() >= HNSW_REBUILD_MIN_ROWS
            && Self::is_indexable_dimension(dimension, self.halfvec)
        {
            let index = Self::vector_index_name(coll, self.halfvec);
            if self.index_state(&index).await? == Some(true) {
                return self
                    .upsert_rebuilding_index(coll, &index, points, merge_membership)
                    .await;
            }
        }
        if Self::is_indexable_dimension(dimension, self.halfvec) {
            return self
                .write_points_concurrently(coll, points, merge_membership)
                .await;
        }
        Self::write_points(&self.db, &self.qualified(coll), points, merge_membership).await
    }

    /// [`Self::write_points`] for a large batch into an HNSW-indexed
    /// collection: if the batch would add at least [`HNSW_REBUILD_RATIO`] x
    /// the collection's current rows to the index, drop the index, write the
    /// rows, and build it again — all in one transaction.
    ///
    /// An incremental HNSW insert is a graph search plus neighbour-page
    /// rewrites per row (~1.7 ms at 20k 384-d rows here), while `CREATE
    /// INDEX` builds in memory and in parallel (~0.15 ms per row), so for a
    /// bulk load a rebuild is ~10x cheaper. The rebuild holds an `ACCESS
    /// EXCLUSIVE` lock on the collection until commit, so concurrent searches
    /// of *this* collection wait for the load instead of reading a
    /// half-indexed table; a failure rolls the whole thing back, index
    /// included. The index is rebuilt under the same name and parameters.
    async fn upsert_rebuilding_index(
        &self,
        coll: &str,
        index: &str,
        points: &[VectorPoint],
        merge_membership: bool,
    ) -> VectorDBResult<()> {
        let storage = |e: sea_orm::DbErr| VectorDBError::StorageError(e.to_string());
        let ids: Vec<Uuid> = points.iter().map(|p| p.id).collect();
        let row = self
            .db
            .query_one_raw(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                format!(
                    "SELECT (SELECT count(*) FROM {table}) AS total,
                            (SELECT count(*) FROM {table} WHERE id = ANY($1::uuid[])) AS present",
                    table = self.qualified(coll),
                ),
                [ids.into()],
            ))
            .await
            .map_err(storage)?;
        let (total, present) = match row {
            Some(r) => (
                r.try_get::<i64>("", "total").map_err(storage)?,
                r.try_get::<i64>("", "present").map_err(storage)?,
            ),
            None => (0, 0),
        };
        // Index inserts this batch can cause: every new row plus, as an upper
        // bound, every existing row it rewrites (an update writes a new tuple
        // and so a new index entry). A row whose vector and metadata are
        // unchanged is skipped by `write_points` and costs none, so this
        // over-counts re-indexed points; the ratio leaves room for that.
        let incoming = i64::try_from(points.len()).unwrap_or(i64::MAX);
        if (incoming as f64) < HNSW_REBUILD_RATIO * total as f64 {
            return self
                .write_points_concurrently(coll, points, merge_membership)
                .await;
        }

        let rows_after = total.saturating_add(incoming.saturating_sub(present));
        let dimension = points.first().map_or(0, |p| p.vector.len());
        let txn = self.db.begin().await.map_err(storage)?;
        txn.execute_unprepared(&format!("DROP INDEX {}", self.qualified(index)))
            .await
            .map_err(storage)?;
        Self::write_points(&txn, &self.qualified(coll), points, merge_membership).await?;
        txn.execute_unprepared(&format!(
            "SET LOCAL maintenance_work_mem = '{}kB'; \
             SET LOCAL max_parallel_maintenance_workers = {}",
            Self::hnsw_build_budget_kb(&self.tuning, rows_after, dimension),
            self.tuning.maintenance_workers(HNSW_BUILD_WORKERS)
        ))
        .await
        .map_err(storage)?;
        txn.execute_unprepared(&Self::vector_index_ddl(
            &self.tuning,
            coll,
            &self.qualified(coll),
            dimension,
            false,
            self.halfvec,
        ))
        .await
        .map_err(storage)?;
        txn.commit().await.map_err(storage)?;
        debug!(
            "rebuilt HNSW index {index} on {coll} after a {incoming}-point load ({rows_after} rows)"
        );
        Ok(())
    }

    /// `maintenance_work_mem` (kB) for an in-memory HNSW build of `rows`
    /// `dimension`-d vectors: the vector plus `2 * m` neighbour slots and
    /// element overhead per row, with headroom, clamped to
    /// [`HNSW_BUILD_BUDGET_MIN_KB`, `HNSW_BUILD_BUDGET_MAX_KB`]. A build that
    /// outgrows the budget does not fail — pgvector finishes it on disk, much
    /// more slowly — so this only has to be roughly right.
    fn hnsw_build_budget_kb(tuning: &PgVectorTuning, rows: i64, dimension: usize) -> i64 {
        let per_row = (dimension as i64) * 4 + i64::from(tuning.hnsw_m) * 2 * 10 + 200;
        let bytes = rows.max(0).saturating_mul(per_row).saturating_mul(3) / 2;
        (bytes / 1024).clamp(HNSW_BUILD_BUDGET_MIN_KB, tuning.build_budget_max_kb)
    }

    /// Write `points` into `coll` (see [`Self::upsert_points`]) on `conn`.
    /// `points` must already be folded to one entry per distinct id —
    /// [`Self::upsert_points`] does that for every caller.
    async fn write_points<C: ConnectionTrait>(
        conn: &C,
        table: &str,
        points: &[VectorPoint],
        merge_membership: bool,
    ) -> VectorDBResult<()> {
        for stmt in Self::upsert_statements(table, points, merge_membership, WRITE_BATCH) {
            conn.execute_raw(stmt)
                .await
                .map_err(|e| VectorDBError::StorageError(e.to_string()))?;
        }
        Ok(())
    }

    /// [`Self::write_points`] on the pool, as up to [`HNSW_INSERT_WRITERS`]
    /// statements in flight at once, for batches that go into a live HNSW
    /// index.
    ///
    /// pgvector maintains the index inside each inserting backend, one row
    /// at a time (~1.2 ms per 384-d row into a 209k-row EdgeType index here),
    /// and concurrent backends insert in parallel: 3 000 rows took 3.65 s
    /// from one statement, 1.53 s from four and no less from eight. The
    /// statements touch disjoint ids (duplicates are folded first) and each
    /// commits on its own — exactly as the sequential chunks already did — so
    /// running them concurrently changes no outcome; the first error is
    /// returned once all have finished.
    async fn write_points_concurrently(
        &self,
        coll: &str,
        points: &[VectorPoint],
        merge_membership: bool,
    ) -> VectorDBResult<()> {
        use futures_util::StreamExt;
        let per_writer = points.len().div_ceil(HNSW_INSERT_WRITERS);
        let batch = per_writer.clamp(HNSW_INSERT_MIN_BATCH, WRITE_BATCH);
        let stmts = Self::upsert_statements(&self.qualified(coll), points, merge_membership, batch);
        if stmts.len() <= 1 {
            for stmt in stmts {
                self.db
                    .execute_raw(stmt)
                    .await
                    .map_err(|e| VectorDBError::StorageError(e.to_string()))?;
            }
            return Ok(());
        }
        let results: Vec<Result<sea_orm::ExecResult, sea_orm::DbErr>> =
            futures_util::stream::iter(stmts.into_iter().map(|stmt| self.db.execute_raw(stmt)))
                .buffer_unordered(HNSW_INSERT_WRITERS)
                .collect()
                .await;
        for r in results {
            r.map_err(|e| VectorDBError::StorageError(e.to_string()))?;
        }
        Ok(())
    }

    /// The upsert statements for `points` (see [`Self::upsert_points`]): one
    /// multi-row `INSERT … ON CONFLICT` per `batch` ids. `points` must already
    /// be folded to one entry per distinct id — [`Self::upsert_points`] does
    /// that for every caller — so the statements touch disjoint rows.
    fn upsert_statements(
        table: &str,
        points: &[VectorPoint],
        merge_membership: bool,
        batch: usize,
    ) -> Vec<Statement> {
        let metadata = if merge_membership {
            MERGED_METADATA
        } else {
            "EXCLUDED.metadata"
        };
        let on_conflict = format!(
            " ON CONFLICT (id) DO UPDATE SET vector = EXCLUDED.vector, metadata = {metadata} \
             WHERE t.vector IS DISTINCT FROM EXCLUDED.vector \
                OR t.metadata IS DISTINCT FROM {metadata}"
        );
        let mut stmts = Vec::with_capacity(points.len().div_ceil(batch.max(1)));
        for chunk in points.chunks(batch.max(1)) {
            let mut sql = format!("INSERT INTO {table} AS t (id, vector, metadata) VALUES ");
            let mut values: Vec<sea_orm::Value> = Vec::with_capacity(chunk.len() * 3);
            for pt in chunk {
                let pt = pt.clone();
                let p = values.len();
                if p > 0 {
                    sql.push_str(", ");
                }
                sql.push_str(&format!(
                    "(${}::uuid, ${}::real[]::vector, ${}::jsonb)",
                    p + 1,
                    p + 2,
                    p + 3
                ));
                values.push(pt.id.into());
                values.push(pt.vector.into());
                // Chunk and summary text is injected into point metadata, so
                // this `jsonb` cast has the same NUL exposure as the graph
                // tables — see `cognee_utils::sanitize`.
                values.push(
                    sanitize_json(serde_json::Value::Object(pt.metadata.into_iter().collect()))
                        .into(),
                );
            }
            sql.push_str(&on_conflict);
            stmts.push(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                &sql,
                values,
            ));
        }
        stmts
    }

    /// The `exact_fallback` column [`Self::candidate_select_sql`] emits.
    fn row_is_exact_fallback(row: &sea_orm::QueryResult) -> VectorDBResult<bool> {
        row.try_get("", "exact_fallback")
            .map_err(|e| VectorDBError::StorageError(e.to_string()))
    }

    /// Make the exact fallback of [`Self::candidate_select_sql`] visible: the
    /// number of queries it answered goes on the current search span as
    /// `cognee.vector.exact_fallbacks` (always, so `0` is distinguishable from
    /// "not instrumented"), and a non-zero count is logged at `debug`. A
    /// fallback is a sequential scan where an index scan was expected, so a
    /// latency regression that comes from it should be attributable — but it
    /// is also the expected answer for every search of a collection smaller
    /// than `top_k`, which is why this is not a warning.
    fn record_exact_fallbacks(coll: &str, top_k: usize, queries: usize) {
        Span::current().record(PGVECTOR_EXACT_FALLBACKS, queries as i64);
        if queries > 0 {
            debug!(
                "pgvector: {queries} search(es) on {coll} got fewer than top_k={top_k} rows \
                 from the HNSW index and were answered by the exact scan"
            );
        }
    }

    /// Decode one `(id, distance, metadata)` query row into a
    /// [`SearchResult`]. Shared by every search path so the metadata decode
    /// and `distance as f32` cast live in one place.
    fn row_to_search_result(row: &sea_orm::QueryResult) -> VectorDBResult<SearchResult> {
        let id: Uuid = row
            .try_get("", "id")
            .map_err(|e| VectorDBError::StorageError(e.to_string()))?;
        let distance: f64 = row
            .try_get("", "distance")
            .map_err(|e| VectorDBError::StorageError(e.to_string()))?;
        Ok(SearchResult {
            id,
            distance: distance as f32,
            metadata: Self::row_metadata(row)?,
        })
    }

    /// A row's `metadata` column as a map; anything but a JSON object is empty.
    fn row_metadata(
        row: &sea_orm::QueryResult,
    ) -> VectorDBResult<HashMap<String, serde_json::Value>> {
        let metadata_val: serde_json::Value = row
            .try_get("", "metadata")
            .map_err(|e| VectorDBError::StorageError(e.to_string()))?;
        Ok(match metadata_val {
            serde_json::Value::Object(map) => map.into_iter().collect(),
            _ => HashMap::new(),
        })
    }

    /// Decode one `(id, metadata)` retrieve row into a [`SearchResult`],
    /// always setting `distance: 0.0`. `retrieve` is a direct fetch (not a
    /// similarity search), so the distance is a placeholder — matching
    /// Python's `ScoredResult(score=0)`. A separate decoder from
    /// `row_to_search_result` because the retrieve query intentionally does
    /// not select a `distance` column (no fake `0 AS distance` is added just
    /// to reuse the other decoder).
    fn row_to_retrieve_result(row: &sea_orm::QueryResult) -> VectorDBResult<SearchResult> {
        let id: Uuid = row
            .try_get("", "id")
            .map_err(|e| VectorDBError::StorageError(e.to_string()))?;
        let metadata_val: serde_json::Value = row
            .try_get("", "metadata")
            .map_err(|e| VectorDBError::StorageError(e.to_string()))?;
        let metadata = match metadata_val {
            serde_json::Value::Object(map) => map
                .into_iter()
                .collect::<HashMap<String, serde_json::Value>>(),
            _ => HashMap::new(),
        };
        Ok(SearchResult {
            id,
            distance: 0.0,
            metadata,
        })
    }
}

#[async_trait]
impl VectorDB for PgVectorAdapter {
    /// Delegates to the inherent [`PgVectorAdapter::close`], so a holder of an
    /// `Arc<dyn VectorDB>` can release the pool without downcasting.
    async fn close(&self) -> VectorDBResult<()> {
        PgVectorAdapter::close(self).await
    }

    /// Delegates to the inherent
    /// [`PgVectorAdapter::create_missing_vector_indexes`], so a holder of an
    /// `Arc<dyn VectorDB>` — the CLI's `vector-reindex`, which never learns
    /// which backend it was handed — can run the backfill without downcasting.
    /// The inherent function stays, and `cognee` re-exports the concrete type,
    /// so an embedder that already has a `PgVectorAdapter` keeps calling it
    /// directly.
    async fn create_missing_vector_indexes(&self) -> VectorDBResult<VectorIndexBackfill> {
        PgVectorAdapter::create_missing_vector_indexes(self).await
    }

    /// Opens a bulk-load scope: from here until the matching
    /// [`end_bulk_load`](VectorDB::end_bulk_load), a collection that has
    /// taken [`BULK_DEFER_RATIO`] x its rows in this scope has its HNSW index
    /// dropped (searches of it run as exact scans meanwhile, so results stay
    /// correct) and rebuilt once, in parallel, when the last scope ends.
    #[allow(clippy::expect_used, reason = "lock poison is unrecoverable")]
    async fn begin_bulk_load(&self) -> VectorDBResult<()> {
        // lock poison is unrecoverable
        self.bulk.lock().expect("bulk-load state lock").depth += 1;
        Ok(())
    }

    #[allow(clippy::expect_used, reason = "lock poison is unrecoverable")]
    async fn end_bulk_load(&self) -> VectorDBResult<()> {
        {
            // lock poison is unrecoverable
            let mut b = self.bulk.lock().expect("bulk-load state lock");
            b.depth = b.depth.saturating_sub(1);
            b.withdraw_prepaid();
        }
        let written = self.take_written(false);
        let pending = self.take_deferred(false);
        let built = self.build_deferred(pending).await;
        let analyzed = self.analyze(written).await;
        built.and(analyzed)
    }

    /// Counts `points` into the collection's `written` total for this load up
    /// front, as a prepaid credit the following batches draw down, so the
    /// first window of a split write meets the [`BULK_DEFER_RATIO`] decision
    /// with the whole write counted — as one `index_points` call of `points`
    /// points would.
    #[allow(clippy::expect_used, reason = "lock poison is unrecoverable")]
    async fn announce_bulk_write(
        &self,
        data_type: &str,
        field_name: &str,
        points: usize,
    ) -> VectorDBResult<()> {
        let coll = Self::collection_name(data_type, field_name)?;
        let points = i64::try_from(points).unwrap_or(i64::MAX);
        // lock poison is unrecoverable
        let mut b = self.bulk.lock().expect("bulk-load state lock");
        if b.depth == 0 || points == 0 || b.deferred.contains_key(&coll) {
            return Ok(());
        }
        let w = b.written.entry(coll.clone()).or_insert(0);
        *w = w.saturating_add(points);
        let credit = b.prepaid.entry(coll).or_insert(0);
        *credit = credit.saturating_add(points);
        Ok(())
    }

    /// Close the scope without running the deferred work — the `Drop` half of
    /// the pairing (see [`BulkLoadGuard`](crate::BulkLoadGuard)).
    ///
    /// Only the depth is reconciled here, and that is the point: a depth stuck
    /// above zero is unrecoverable, because every later batch then takes the
    /// `b.depth > 0` branch of [`Self::upsert_points`], drops the index of any
    /// collection past [`BULK_DEFER_RATIO`] and never reaches an
    /// `end_bulk_load` to build it again. The `deferred` / `written` maps are
    /// deliberately left in place: a `Drop` cannot await, so the index build
    /// and the `ANALYZE` wait for the next scope's `end_bulk_load`, for
    /// [`Self::close`], or for `create_missing_vector_indexes`. Until then the
    /// affected collections answer by exact scan, which is correct — that is
    /// the same state an interrupted load leaves, and it is pinned by
    /// `an_interrupted_bulk_load_leaves_correct_rows_that_the_backfill_reindexes`.
    ///
    /// Announcement credit no batch drew down is withdrawn, as at every scope
    /// end: it counted points into `written` that were never written.
    #[allow(clippy::expect_used, reason = "lock poison is unrecoverable")]
    fn abandon_bulk_load(&self) {
        // lock poison is unrecoverable
        let mut b = self.bulk.lock().expect("bulk-load state lock");
        b.depth = b.depth.saturating_sub(1);
        b.withdraw_prepaid();
        if b.depth == 0 && !b.deferred.is_empty() {
            warn!(
                collections = b.deferred.len(),
                "bulk load abandoned (dropped future or panic): the deferred HNSW \
                 builds are queued for the next bulk load or close(); searches stay \
                 correct by exact scan meanwhile"
            );
        }
    }

    async fn create_collection(
        &self,
        data_type: &str,
        field_name: &str,
        dimension: usize,
    ) -> VectorDBResult<()> {
        let coll = Self::collection_name(data_type, field_name)?;

        if self.has_collection(data_type, field_name).await? {
            return Err(VectorDBError::CollectionExists(coll));
        }
        // A collection the setting names is created at its length.
        let dimension = self.collection_dimensions.length_for(&coll, dimension);

        // Create the vector table.
        //
        // Vectors are kept in the heap row rather than TOASTed: pgvector gives
        // the column `EXTERNAL` storage, so a 384-d vector (1.5 kB) next to a
        // chunk's text in `metadata` crosses the 2 kB TOAST threshold and is
        // moved out of line. Every sequential scan (the exact filtered search,
        // and plain searches of small collections, which the planner rightly
        // serves by scan + sort) then fetches each vector from the TOAST table,
        // and the planner, which does not cost detoasting, cannot see it:
        // measured on 8.6k Entity rows, a scan + top-100 sort took 14-16 ms
        // TOASTed vs 3.7-4.8 ms inline, and an HNSW build 1.6 s vs 0.66 s.
        // `toast_tuple_target = 8160` (the maximum) leaves any row that fits
        // in a page alone; `STORAGE MAIN` makes the vector the last thing moved
        // out when a row does not. Sent as one simple-query string, so the two
        // statements commit or fail together.
        let table = self.qualified(&coll);
        let ddl = format!(
            r#"CREATE TABLE {table} (
                id UUID PRIMARY KEY,
                vector vector({dimension}),
                metadata JSONB NOT NULL DEFAULT '{{}}'
            ) WITH (toast_tuple_target = 8160);
            ALTER TABLE {table} ALTER COLUMN vector SET STORAGE MAIN"#
        );
        self.db
            .execute_unprepared(&ddl)
            .await
            .map_err(|e| VectorDBError::StorageError(e.to_string()))?;

        // Build the ANN index while the table is empty, which is why HNSW and
        // not IVFFlat: IVFFlat derives its centroids from existing rows, so it
        // cannot be built here and would need a rebuild policy. HNSW builds
        // incrementally, so an empty-table CREATE INDEX is instant and takes no
        // meaningful lock.
        //
        // Best-effort on purpose. `CREATE TABLE` above has no `IF NOT EXISTS`
        // and `has_collection` reads only the bookkeeping table, so propagating
        // an error here would leave the table created and unregistered — and
        // every retry would then fail at `CREATE TABLE` with `already exists`,
        // wedging that collection permanently. An index failure (pgvector too
        // old to have the `hnsw` access method, a restricted role, no
        // `maintenance_work_mem`) must degrade to the sequential scan, which is
        // exactly the behaviour before this index existed. The backfill picks it
        // up later.
        if let Err(e) = Self::create_vector_index(
            &self.db,
            &self.tuning,
            &coll,
            &self.qualified(&coll),
            dimension,
            false,
            self.halfvec,
        )
        .await
        {
            warn!(
                "collection {coll} was created without an ANN index, so its searches will \
                 be sequential scans until the backfill runs — `cognee-cli vector-reindex`, \
                 or create_missing_vector_indexes(): {e}"
            );
            // And exact ones: ordered for an index that is not there, a wide
            // collection would cast every vector to fp16 on every search.
            self.mark_unindexed(&coll);
        }

        // NodeSet-membership index for `search_similar_filtered`. Best-effort
        // for the same reason as the HNSW index: the filtered search is exact
        // with or without it, only slower, and the backfill adds it later.
        if let Err(e) = self
            .db
            .execute_unprepared(&Self::set_names_index_ddl(
                &coll,
                &self.qualified(&coll),
                false,
            ))
            .await
        {
            warn!(
                "collection {coll} was created without its NodeSet index, so filtered searches \
                 scan it until the backfill runs: {e}"
            );
        }

        // Register in bookkeeping table.
        let insert = Query::insert()
            .into_table(self.registry())
            .columns([
                VColl::CollectionName,
                VColl::DataType,
                VColl::FieldName,
                VColl::Dimension,
            ])
            .values_panic([
                coll.clone().into(),
                data_type.to_string().into(),
                field_name.to_string().into(),
                (dimension as i32).into(),
            ])
            .on_conflict(
                OnConflict::column(VColl::CollectionName)
                    .do_nothing()
                    .to_owned(),
            )
            .to_owned();

        self.db
            .execute_raw(self.build(&insert))
            .await
            .map_err(|e| VectorDBError::StorageError(e.to_string()))?;

        self.remember(&coll);
        self.remember_width(&coll, dimension);
        debug!("created collection {coll} (dim={dimension})");
        Ok(())
    }

    async fn has_collection(&self, data_type: &str, field_name: &str) -> VectorDBResult<bool> {
        let coll = Self::collection_name(data_type, field_name)?;
        if self.is_known(&coll) {
            return Ok(true);
        }

        let inner = Query::select()
            .expr(Expr::val(1))
            .from(self.registry())
            .and_where(sea_orm::ExprTrait::eq(
                Expr::col(VColl::CollectionName),
                coll.clone(),
            ))
            .to_owned();

        let query = Query::select()
            .expr_as(Expr::exists(inner), Alias::new("exists"))
            .to_owned();

        let row = self
            .db
            .query_one_raw(self.build(&query))
            .await
            .map_err(|e| VectorDBError::StorageError(e.to_string()))?;

        let exists = match row {
            Some(r) => r
                .try_get::<bool>("", "exists")
                .map_err(|e| VectorDBError::StorageError(e.to_string()))?,
            None => false,
        };
        if exists {
            self.remember(&coll);
            // Cold path only, so this is once per collection per process — see
            // the method's own note on why it lives here.
            self.check_vector_index(&coll).await;
        }
        Ok(exists)
    }

    #[instrument(
        name = "cognee.db.vector.upsert",
        level = "info",
        skip_all,
        fields(
            cognee.db.system = "pgvector",
            cognee.vector.collection = tracing::field::Empty,
            cognee.db.row_count = tracing::field::Empty,
        ),
        err,
    )]
    async fn index_points(
        &self,
        data_type: &str,
        field_name: &str,
        points: &[VectorPoint],
    ) -> VectorDBResult<()> {
        if points.is_empty() {
            return Ok(());
        }

        let coll = Self::collection_name(data_type, field_name)?;
        Span::current().record(COGNEE_VECTOR_COLLECTION, coll.as_str());
        self.require_own_collection(data_type, field_name, &coll)
            .await?;

        // Every point against the width the collection holds, cut to it when
        // the setting names the collection (Python's `create_data_points`:
        // `_require_length`, then `shorten_vector`).
        let points = &*self.points_for(&coll, points, false).await?;

        // `vector <=> $1` is NaN when either operand has zero norm, so these
        // rows score and sort unusably once written.
        warn_zero_norm_points("pgvector", &coll, points);

        // Point IDs are content-addressed, so the same point is re-indexed
        // once per dataset. A plain `metadata = EXCLUDED.metadata` overwrite
        // would drop earlier datasets' `dataset_id` (cross-dataset dedup bug),
        // so the stored membership is unioned in, mirroring the in-memory /
        // lancedb adapters and Python's union semantics.
        if let Err(e) = self.upsert_points(&coll, points, true).await {
            self.forget_if_missing(&coll, &e);
            return Err(e);
        }

        Span::current().record(COGNEE_DB_ROW_COUNT, points.len() as i64);
        Ok(())
    }

    #[instrument(
        name = "cognee.db.vector.upsert_raw",
        level = "info",
        skip_all,
        fields(
            cognee.db.system = "pgvector",
            cognee.vector.collection = tracing::field::Empty,
            cognee.db.row_count = tracing::field::Empty,
        ),
        err,
    )]
    async fn upsert_raw_vectors(
        &self,
        data_type: &str,
        field_name: &str,
        points: &[VectorPoint],
    ) -> VectorDBResult<()> {
        // Empty input is a no-op — must not touch `points[0]`.
        if points.is_empty() {
            return Ok(());
        }

        let coll = Self::collection_name(data_type, field_name)?;
        Span::current().record(COGNEE_VECTOR_COLLECTION, coll.as_str());
        self.require_own_collection(data_type, field_name, &coll)
            .await?;
        // Raw upsert writes system-owned collections (TruthCentroid_vector and
        // friends); a zero-norm centroid stored here is unsearchable too.
        warn_zero_norm_points("pgvector", &coll, points);

        // Self-create the collection when absent, at the collection's length
        // for the longest vector (nothing else ever creates a system-owned
        // collection like TruthCentroid_vector). The points are checked
        // first, so a refused call creates nothing (Python's
        // `validate_raw_vector_points`). A raw vector may have the model's
        // length or, copied from a collection cut the same way, the
        // collection's.
        let expected_dim = self.collection_dimensions.create_length_for(&coll, points);
        let points = if self.has_collection(data_type, field_name).await? {
            self.points_for(&coll, points, true).await?
        } else {
            let points = self
                .collection_dimensions
                .points_for(&coll, points, expected_dim)?;
            self.create_collection(data_type, field_name, expected_dim)
                .await?;
            points
        };
        let points = &*points;

        // Unlike `index_points`, prior dataset membership is NOT unioned in;
        // the incoming metadata is written verbatim (full replace on conflict).
        if let Err(e) = self.upsert_points(&coll, points, false).await {
            // The self-create guard above asks `has_collection`, which answers
            // from a positive-only cache: a collection dropped behind this
            // adapter's back — a second adapter, the CLI, the Python SDK — is
            // still remembered, so the guard skips the create and the write
            // fails on a table that is not there. Before the cache that case
            // was handled transparently, and for a system-owned collection like
            // `TruthCentroid_vector` nothing else ever creates it, so failing
            // once and recovering on the *next* call is a regression worth
            // undoing. `forget_if_missing` has just evicted it, so recreate and
            // retry exactly once; anything else propagates untouched.
            if !self.forget_if_missing(&coll, &e) {
                return Err(e);
            }
            match self
                .create_collection(data_type, field_name, expected_dim)
                .await
            {
                // Lost a race to recreate it: the collection is there either
                // way, which is all the retry needs.
                Ok(()) | Err(VectorDBError::CollectionExists(_)) => {}
                Err(create_err) => return Err(create_err),
            }
            self.upsert_points(&coll, points, false)
                .await
                .inspect_err(|e| {
                    self.forget_if_missing(&coll, e);
                })?;
        }

        Span::current().record(COGNEE_DB_ROW_COUNT, points.len() as i64);
        Ok(())
    }

    #[instrument(
        name = "cognee.db.vector.search",
        level = "info",
        skip_all,
        fields(
            cognee.db.system = "pgvector",
            cognee.vector.collection = tracing::field::Empty,
            cognee.vector.result_count = tracing::field::Empty,
            cognee.vector.exact_fallbacks = tracing::field::Empty,
        ),
        err,
    )]
    async fn search_similar(
        &self,
        data_type: &str,
        field_name: &str,
        query_vector: &[f32],
        top_k: usize,
    ) -> VectorDBResult<Vec<SearchResult>> {
        let coll = Self::collection_name(data_type, field_name)?;
        Span::current().record(COGNEE_VECTOR_COLLECTION, coll.as_str());
        self.require_own_collection(data_type, field_name, &coll)
            .await?;
        warn_zero_norm_query("pgvector", &coll, query_vector);
        let query_vector = &*self.query_for(&coll, query_vector).await?;

        let vec_str = Self::format_vector(query_vector);

        // cosine distance `<=>` returns 0..2 (0 = identical), the score as is.
        // `LIMIT` is a literal, not a bind parameter: sqlx prepares and caches
        // the statement, and after five executions Postgres may switch it to a
        // generic plan, which has to cost `LIMIT $2` without knowing the value
        // and assumes 10% of the table. From a few thousand rows that makes a
        // sequential scan plus sort look cheaper than the HNSW index scan —
        // measured 15–23 ms vs 1.7 ms on a 4 320-row Entity collection. A
        // literal keeps the generic plan on the index (`candidate_select_sql`
        // interpolates it).
        let dim = query_vector.len();
        // The outer ORDER BY restores exact distance order over the (at most
        // `top_k`) rows an iterative `relaxed_order` scan returns.
        //
        // Read once and used twice: the ordering expression and the session
        // settings have to agree about whether this collection has an index
        // right now, and two reads of the mutex could straddle a `DROP INDEX`.
        let indexless = self.is_deferred(&coll) || self.is_unindexed(&coll).await;
        let order = Self::candidate_order_expr("$1", dim, top_k, self.halfvec, indexless);
        let candidates = Self::candidate_select_sql(
            &self.qualified(&coll),
            "$1::vector",
            &order,
            top_k,
            Self::ann_scan_is_approximate(dim, top_k, self.halfvec, indexless),
        );
        let sql = format!(
            r#"SELECT id, distance, metadata, exact_fallback FROM ({candidates}) r
               ORDER BY distance"#
        );

        // `ef_search` must cover `top_k`, or the index scan ends early and the
        // LIMIT is silently unmet — see `ann_search_locals`.
        let rows = self
            .query_all_maybe_locals(
                Self::ann_search_locals(
                    self.tuned_sessions,
                    self.iterative_scan,
                    top_k,
                    dim,
                    self.halfvec,
                    indexless,
                ),
                Statement::from_sql_and_values(DatabaseBackend::Postgres, &sql, [vec_str.into()]),
            )
            .await
            .inspect_err(|e| {
                self.forget_if_missing(&coll, e);
            })?;

        let mut results = Vec::with_capacity(rows.len());
        for row in &rows {
            results.push(Self::row_to_search_result(row)?);
        }
        let fell_back = rows.first().map(Self::row_is_exact_fallback).transpose()? == Some(true);
        Self::record_exact_fallbacks(&coll, top_k, usize::from(fell_back));

        Span::current().record(COGNEE_VECTOR_RESULT_COUNT, results.len() as i64);
        Ok(results)
    }

    #[instrument(
        name = "cognee.db.vector.search_filtered",
        level = "info",
        skip_all,
        fields(
            cognee.db.system = "pgvector",
            cognee.vector.collection = tracing::field::Empty,
            cognee.vector.result_count = tracing::field::Empty,
        ),
        err,
    )]
    async fn search_similar_filtered(
        &self,
        data_type: &str,
        field_name: &str,
        query_vector: &[f32],
        top_k: usize,
        node_name: Option<&[String]>,
        node_name_filter_operator: &str,
    ) -> VectorDBResult<Vec<SearchResult>> {
        // No filter requested — identical to the unfiltered similarity search.
        let requested: &[String] = match node_name {
            Some(names) if !names.is_empty() => names,
            _ => {
                return self
                    .search_similar(data_type, field_name, query_vector, top_k)
                    .await;
            }
        };

        let coll = Self::collection_name(data_type, field_name)?;
        Span::current().record(COGNEE_VECTOR_COLLECTION, coll.as_str());
        self.require_own_collection(data_type, field_name, &coll)
            .await?;
        warn_zero_norm_query("pgvector", &coll, query_vector);
        let query_vector = &*self.query_for(&coll, query_vector).await?;

        let vec_str = Self::format_vector(query_vector);
        // Exact filter-then-limit, as one statement. The NodeSet predicate
        // runs *before* the ORDER BY distance LIMIT, so every returned row is
        // in-set and none is crowded out — exact at any size. It is phrased
        // over `cognee_vector_set_names(metadata)` (see the migrator), which
        // the collection's GIN index answers directly: `&&` = any requested
        // name (OR), `@>` = all of them (AND), with exactly
        // `node_filter::metadata_matches_node_filter`'s semantics.
        //
        // The HNSW index must stay out of this query: pgvector post-filters an
        // index scan (it yields roughly `hnsw.ef_search` candidates by distance
        // alone and the WHERE clause is applied to *those*), so a selective
        // filter would return fewer than `top_k` rows, or none —
        // `test_search_similar_filtered_filter_then_limit` pins that with 64
        // zero-distance out-of-set rows crowding 2 in-set ones. Ordering by
        // `distance + 0` is not an expression the HNSW opclass can order by, so
        // the planner cannot pick the index scan, while the GIN bitmap scan
        // (the old `SET LOCAL enable_bitmapscan = off` ruled that out too)
        // stays available. `id` breaks distance ties deterministically.
        let predicate = if node_name_filter_operator == "AND" {
            "@>"
        } else {
            "&&"
        };
        let limit = i64::try_from(top_k).unwrap_or(i64::MAX);
        let sql = format!(
            r#"SELECT id, vector <=> $1::vector AS distance, metadata
               FROM {table}
               WHERE cognee_vector_set_names(metadata) {predicate} $2::text[]
               ORDER BY (vector <=> $1::vector) + 0, id
               LIMIT {limit}"#,
            table = self.qualified(&coll),
        );
        // This is the query `plan_cache_mode = force_custom_plan` exists for —
        // the `$2::text[]` of names a generic plan has to cost blind. On this
        // adapter's own pools that is already a connection option, so
        // `filtered_search_locals` is `None` and the search stays one plain
        // statement; on a caller-owned connection it rides in as a `SET LOCAL`.
        let rows = self
            .query_all_maybe_locals(
                Self::filtered_search_locals(self.tuned_sessions),
                Statement::from_sql_and_values(
                    DatabaseBackend::Postgres,
                    &sql,
                    [vec_str.into(), requested.to_vec().into()],
                ),
            )
            .await
            .inspect_err(|e| {
                self.forget_if_missing(&coll, e);
            })?;

        let mut results = Vec::with_capacity(rows.len());
        for row in &rows {
            results.push(Self::row_to_search_result(row)?);
        }

        Span::current().record(COGNEE_VECTOR_RESULT_COUNT, results.len() as i64);
        Ok(results)
    }

    #[instrument(
        name = "cognee.db.vector.retrieve",
        level = "info",
        skip_all,
        fields(
            cognee.db.system = "pgvector",
            cognee.vector.collection = tracing::field::Empty,
            cognee.vector.result_count = tracing::field::Empty,
        ),
        err,
    )]
    async fn retrieve(
        &self,
        data_type: &str,
        field_name: &str,
        ids: &[Uuid],
    ) -> VectorDBResult<Vec<SearchResult>> {
        let coll = Self::collection_name(data_type, field_name)?;
        if ids.is_empty() {
            return Ok(vec![]);
        }
        Span::current().record(COGNEE_VECTOR_COLLECTION, coll.as_str());

        // Missing collection → empty (deliberate Python-parity divergence from
        // search_similar/delete_points/collection_size; see the trait
        // doc-comment on `retrieve`). Prefer the explicit pre-check over
        // parsing a Postgres "relation does not exist" error.
        if !self.has_collection(data_type, field_name).await? {
            return Ok(vec![]);
        }

        // One `uuid[]` parameter per `ID_BATCH` ids: a constant statement
        // text (cached prepared statement) instead of a 100-placeholder
        // `IN (…)` list per round trip.
        let mut results = Vec::with_capacity(ids.len());
        for chunk in ids.chunks(ID_BATCH) {
            let sql = format!(
                "SELECT id, metadata FROM {} WHERE id = ANY($1::uuid[])",
                self.qualified(&coll)
            );
            let values: Vec<sea_orm::Value> = vec![chunk.to_vec().into()];
            let rows = match self
                .db
                .query_all_raw(Statement::from_sql_and_values(
                    DatabaseBackend::Postgres,
                    &sql,
                    values,
                ))
                .await
                .map_err(|e| VectorDBError::StorageError(e.to_string()))
            {
                Ok(rows) => rows,
                // Dropped since `has_collection` (cached) said it exists: the
                // same "missing → empty" answer as the pre-check — but only
                // for the ids this call had not reached yet. Earlier `ID_BATCH`
                // chunks really did find their rows, and `vec![]` reported that
                // partial success as total absence, which reads to a caller as
                // "none of these ids exist" rather than "the collection went
                // away mid-read". Returning what was found keeps the documented
                // "ids not present are silently absent" semantics.
                Err(e) if self.forget_if_missing(&coll, &e) => return Ok(results),
                Err(e) => return Err(e),
            };
            for row in &rows {
                results.push(Self::row_to_retrieve_result(row)?);
            }
        }

        Span::current().record(COGNEE_VECTOR_RESULT_COUNT, results.len() as i64);
        Ok(results)
    }

    #[instrument(
        name = "cognee.db.vector.score_by_ids",
        level = "info",
        skip_all,
        fields(
            cognee.db.system = "pgvector",
            cognee.vector.collection = tracing::field::Empty,
            cognee.vector.result_count = tracing::field::Empty,
        ),
        err,
    )]
    async fn score_by_ids(
        &self,
        data_type: &str,
        field_name: &str,
        ids: &[Uuid],
        query_vector: &[f32],
    ) -> VectorDBResult<Option<Vec<SearchResult>>> {
        let coll = Self::collection_name(data_type, field_name)?;
        if ids.is_empty() {
            return Ok(Some(vec![]));
        }
        Span::current().record(COGNEE_VECTOR_COLLECTION, coll.as_str());
        warn_zero_norm_query("pgvector", &coll, query_vector);
        if !self.in_own_schema(data_type, field_name, &coll).await? {
            return Ok(Some(vec![]));
        }
        let query_vector = &*self.query_for(&coll, query_vector).await?;

        // Filter by primary key, then score: no ORDER BY on distance, so the
        // HNSW index (which could drop far-away rows) is never in play and
        // every requested row is scored exactly in fp32.
        let sql = format!(
            r#"SELECT id, vector <=> $1::vector AS distance, metadata
               FROM {table}
               WHERE id = ANY($2::uuid[])"#,
            table = self.qualified(&coll),
        );
        let vec_str = Self::format_vector(query_vector);
        // An id repeated across two chunks would be answered twice.
        let ids = unique_ids(ids);
        let mut results = Vec::with_capacity(ids.len());
        for chunk in ids.chunks(ID_BATCH) {
            let rows = match self
                .db
                .query_all_raw(Statement::from_sql_and_values(
                    DatabaseBackend::Postgres,
                    &sql,
                    [vec_str.clone().into(), chunk.to_vec().into()],
                ))
                .await
                .map_err(|e| VectorDBError::StorageError(e.to_string()))
            {
                Ok(rows) => rows,
                // A missing table answers `[]` without a `has_collection`
                // round trip first (the caller has just checked it); one
                // dropped mid-read keeps what the earlier chunks found, as
                // `retrieve` does.
                Err(e) if self.forget_if_missing(&coll, &e) => break,
                Err(e) => return Err(e),
            };
            for row in &rows {
                results.push(Self::row_to_search_result(row)?);
            }
        }

        Span::current().record(COGNEE_VECTOR_RESULT_COUNT, results.len() as i64);
        Ok(Some(results))
    }

    /// Python's `PGVectorAdapter.score_by_ids_batch`: one statement per id
    /// chunk with a distance per query vector, so the rows are visited once
    /// and the distances are computed in Postgres, exactly as
    /// [`score_by_ids`](VectorDB::score_by_ids) computes them (`vector <=>`,
    /// `NaN` for a zero-norm row or query) — no vector leaves the database.
    #[instrument(
        name = "cognee.db.vector.score_by_ids_batch",
        level = "info",
        skip_all,
        fields(
            cognee.db.system = "pgvector",
            cognee.vector.collection = tracing::field::Empty,
            cognee.vector.result_count = tracing::field::Empty,
        ),
        err,
    )]
    async fn score_by_ids_batch(
        &self,
        data_type: &str,
        field_name: &str,
        ids: &[Uuid],
        query_vectors: &[Vec<f32>],
    ) -> VectorDBResult<Option<Vec<Vec<SearchResult>>>> {
        let coll = Self::collection_name(data_type, field_name)?;
        let mut results: Vec<Vec<SearchResult>> = vec![Vec::new(); query_vectors.len()];
        if ids.is_empty() || query_vectors.is_empty() {
            return Ok(Some(results));
        }
        Span::current().record(COGNEE_VECTOR_COLLECTION, coll.as_str());
        warn_zero_norm_query_batch("pgvector", &coll, query_vectors);
        if !self.in_own_schema(data_type, field_name, &coll).await? {
            return Ok(Some(results));
        }
        let queries: Vec<&[f32]> = query_vectors.iter().map(Vec::as_slice).collect();
        let query_vectors = self.queries_for(&coll, &queries).await?;

        let table = self.qualified(&coll);
        // An id repeated across two chunks would be answered twice.
        let ids = unique_ids(ids);
        let mut offset = 0;
        for group in query_vectors.chunks(SCORE_QUERIES_PER_STATEMENT) {
            // Filter by primary key, then score, as `score_by_ids`: no ORDER BY
            // on distance, so the HNSW index is never in play.
            let distances = (1..=group.len())
                .map(|param| format!("vector <=> ${param}::vector"))
                .collect::<Vec<_>>()
                .join(", ");
            let sql = format!(
                r#"SELECT id, ARRAY[{distances}]::float8[] AS distances, metadata
                   FROM {table}
                   WHERE id = ANY(${ids_param}::uuid[])"#,
                ids_param = group.len() + 1,
            );
            let vec_strs: Vec<sea_orm::Value> = group
                .iter()
                .map(|v| Self::format_vector(v).into())
                .collect();
            for chunk in ids.chunks(ID_BATCH) {
                let mut values = vec_strs.clone();
                values.push(chunk.to_vec().into());
                let rows = match self
                    .db
                    .query_all_raw(Statement::from_sql_and_values(
                        DatabaseBackend::Postgres,
                        &sql,
                        values,
                    ))
                    .await
                    .map_err(|e| VectorDBError::StorageError(e.to_string()))
                {
                    Ok(rows) => rows,
                    // Dropped mid-read: keep what the earlier statements found,
                    // as `score_by_ids` does.
                    Err(e) if self.forget_if_missing(&coll, &e) => {
                        return Ok(Some(results));
                    }
                    Err(e) => return Err(e),
                };
                for row in &rows {
                    let id: Uuid = row
                        .try_get("", "id")
                        .map_err(|e| VectorDBError::StorageError(e.to_string()))?;
                    let row_distances: Vec<f64> = row
                        .try_get("", "distances")
                        .map_err(|e| VectorDBError::StorageError(e.to_string()))?;
                    if row_distances.len() != group.len() {
                        return Err(VectorDBError::StorageError(format!(
                            "score_by_ids_batch: {} distances for {} query vectors",
                            row_distances.len(),
                            group.len()
                        )));
                    }
                    let metadata = Self::row_metadata(row)?;
                    for (list, distance) in results[offset..].iter_mut().zip(row_distances) {
                        list.push(SearchResult {
                            id,
                            distance: distance as f32,
                            metadata: metadata.clone(),
                        });
                    }
                }
            }
            offset += group.len();
        }

        Span::current().record(
            COGNEE_VECTOR_RESULT_COUNT,
            results.iter().map(Vec::len).sum::<usize>() as i64,
        );
        Ok(Some(results))
    }

    #[instrument(
        name = "cognee.db.vector.batch_search_similar",
        level = "info",
        skip_all,
        fields(
            cognee.db.system = "pgvector",
            cognee.vector.collection = tracing::field::Empty,
            cognee.vector.result_count = tracing::field::Empty,
            cognee.vector.exact_fallbacks = tracing::field::Empty,
        ),
        err,
    )]
    async fn batch_search_similar(
        &self,
        data_type: &str,
        field_name: &str,
        query_vectors: &[Vec<f32>],
        top_k: usize,
    ) -> VectorDBResult<Vec<Vec<SearchResult>>> {
        if query_vectors.is_empty() {
            return Ok(vec![]);
        }
        let coll = Self::collection_name(data_type, field_name)?;
        Span::current().record(COGNEE_VECTOR_COLLECTION, coll.as_str());
        self.require_own_collection(data_type, field_name, &coll)
            .await?;
        // This override never routes through `search_similar`, so the
        // single-query warning would otherwise never fire on this path.
        warn_zero_norm_query_batch("pgvector", &coll, query_vectors);
        // Every query, not just the first: `dim` below is read from the first
        // one, and a later query of another width would otherwise reach the
        // engine as a bare `different vector dimensions` error. Each is cut
        // for the collection, so `dim` is the width it holds.
        let queries: Vec<&[f32]> = query_vectors.iter().map(Vec::as_slice).collect();
        let query_vectors = self.queries_for(&coll, &queries).await?;

        // One round-trip for the whole batch instead of the default's one query
        // per vector: unnest the query vectors with ordinality and run the ANN
        // search for each via a LATERAL join. Vector literals and `top_k` are
        // numeric-only, so inlining them carries no injection risk (same approach
        // as `search_similar`; `coll` is a validated identifier).
        let dim = query_vectors.first().map_or(self.dimension, |q| q.len());
        let array_literal = query_vectors
            .iter()
            .map(|v| format!("'{}'::vector", Self::format_vector(v)))
            .collect::<Vec<_>>()
            .join(", ");
        // One read, like `search_similar`: the ordering and the settings must
        // agree about whether the index is there.
        let indexless = self.is_deferred(&coll) || self.is_unindexed(&coll).await;
        let order = Self::candidate_order_expr("q.vec", dim, top_k, self.halfvec, indexless);
        // Per query, so one query trapped in a closed corner of the HNSW
        // graph falls back to the exact scan without dragging the others.
        let candidates = Self::candidate_select_sql(
            &self.qualified(&coll),
            "q.vec",
            &order,
            top_k,
            Self::ann_scan_is_approximate(dim, top_k, self.halfvec, indexless),
        );

        let sql = format!(
            r#"SELECT q.idx AS idx, t.id AS id, t.distance AS distance, t.metadata AS metadata,
                      t.exact_fallback AS exact_fallback
               FROM unnest(ARRAY[{array_literal}]) WITH ORDINALITY AS q(vec, idx)
               CROSS JOIN LATERAL ({candidates}) t
               ORDER BY q.idx, t.distance"#
        );

        // Each LATERAL subquery is its own index scan with its own `LIMIT
        // {top_k}`, so this path needs the same `ef_search` floor as
        // `search_similar` or every one of them ends early.
        let rows = self
            .query_all_maybe_locals(
                Self::ann_search_locals(
                    self.tuned_sessions,
                    self.iterative_scan,
                    top_k,
                    dim,
                    self.halfvec,
                    indexless,
                ),
                Statement::from_string(DatabaseBackend::Postgres, sql),
            )
            .await
            .inspect_err(|e| {
                self.forget_if_missing(&coll, e);
            })?;

        // Pre-size one bucket per query; `idx` (1-based ordinality) routes each row
        // back to its query, and queries with no hits keep their empty bucket.
        let mut results: Vec<Vec<SearchResult>> =
            (0..query_vectors.len()).map(|_| Vec::new()).collect();
        let mut total = 0usize;
        // Per query: every row of a query that fell back carries the flag.
        let mut fell_back = vec![false; query_vectors.len()];
        for row in &rows {
            let idx: i64 = row
                .try_get("", "idx")
                .map_err(|e| VectorDBError::StorageError(e.to_string()))?;
            let slot = (idx as usize).saturating_sub(1);
            let result = Self::row_to_search_result(row)?;
            if let Some(bucket) = results.get_mut(slot) {
                bucket.push(result);
                total += 1;
            }
            if let Some(flag) = fell_back.get_mut(slot) {
                *flag |= Self::row_is_exact_fallback(row)?;
            }
        }
        Self::record_exact_fallbacks(&coll, top_k, fell_back.iter().filter(|f| **f).count());
        Span::current().record(COGNEE_VECTOR_RESULT_COUNT, total as i64);
        Ok(results)
    }

    #[instrument(
        name = "cognee.db.vector.delete_collection",
        level = "info",
        skip_all,
        fields(
            cognee.db.system = "pgvector",
            cognee.vector.collection = tracing::field::Empty,
        ),
        err,
    )]
    async fn delete_collection(&self, data_type: &str, field_name: &str) -> VectorDBResult<()> {
        let coll = Self::collection_name(data_type, field_name)?;
        Span::current().record(COGNEE_VECTOR_COLLECTION, coll.as_str());

        // Evicted first: whatever happens below, the next `has_collection`
        // asks the database, and no open bulk-load scope still expects to
        // index or analyse this table at its end.
        self.forget(&coll);
        self.forget_bulk(&coll);

        let result = async {
            // Unconditional: on a pinned adapter the table is schema-qualified
            // (see `Self::qualified`), so `IF EXISTS` can only drop this
            // schema's own table, never `public`'s same-named one. The
            // existence probe that used to guard the bare-name drop went
            // through `has_collection`, which re-cached the collection right
            // before the drop and so left it "known" after it.
            let drop = Table::drop()
                .table(self.table_ref(&coll))
                .if_exists()
                .to_owned();

            self.db
                .execute_unprepared(&drop.to_string(PostgresQueryBuilder))
                .await
                .map_err(|e| VectorDBError::StorageError(e.to_string()))?;

            let delete = Query::delete()
                .from_table(self.registry())
                .and_where(sea_orm::ExprTrait::eq(
                    Expr::col(VColl::CollectionName),
                    &coll,
                ))
                .to_owned();

            self.db
                .execute_raw(self.build(&delete))
                .await
                .map_err(|e| VectorDBError::StorageError(e.to_string()))?;
            Ok(())
        }
        .await;

        // And evicted again afterwards, on every exit: drop, then evict, as
        // Python does (topoteretes/cognee@351fc3274
        // cognee/infrastructure/databases/vector/pgvector/PGVectorAdapter.py:833-845),
        // so a lookup that raced the statements above cannot leave a cache
        // entry outliving the table.
        self.forget(&coll);
        self.forget_bulk(&coll);
        result
    }

    #[instrument(
        name = "cognee.db.vector.delete",
        level = "info",
        skip_all,
        fields(
            cognee.db.system = "pgvector",
            cognee.vector.collection = tracing::field::Empty,
            cognee.db.row_count = tracing::field::Empty,
        ),
        err,
    )]
    async fn delete_points(
        &self,
        data_type: &str,
        field_name: &str,
        point_ids: &[Uuid],
    ) -> VectorDBResult<()> {
        if point_ids.is_empty() {
            return Ok(());
        }

        let coll = Self::collection_name(data_type, field_name)?;
        Span::current().record(COGNEE_VECTOR_COLLECTION, coll.as_str());
        self.require_own_collection(data_type, field_name, &coll)
            .await?;

        // Before the first `DELETE`, not only after the last: a chunk that
        // fails mid-loop leaves the earlier chunks committed and returns, and
        // a concurrent batch reads the cache in the window between the last
        // `DELETE` committing and the call below. Either would leave a
        // remembered count that is no longer a lower bound.
        self.forget_bulk_live_rows(&coll);

        // `= ANY($1::uuid[])` per `ID_BATCH` ids rather than one bind
        // parameter per id, which failed past PostgreSQL's 65 535.
        for chunk in point_ids.chunks(ID_BATCH) {
            self.db
                .execute_raw(Statement::from_sql_and_values(
                    DatabaseBackend::Postgres,
                    format!(
                        "DELETE FROM {} WHERE id = ANY($1::uuid[])",
                        self.qualified(&coll)
                    ),
                    [chunk.to_vec().into()],
                ))
                .await
                .map_err(|e| VectorDBError::StorageError(e.to_string()))
                .inspect_err(|e| {
                    self.forget_if_missing(&coll, e);
                })?;
        }

        // A bulk load brackets this collection's live size from the last
        // count it took and the points written since; that bracket assumes
        // the collection only grows. See `forget_bulk_live_rows`.
        self.forget_bulk_live_rows(&coll);

        Span::current().record(COGNEE_DB_ROW_COUNT, point_ids.len() as i64);
        Ok(())
    }

    async fn collection_size(&self, data_type: &str, field_name: &str) -> VectorDBResult<usize> {
        let coll = Self::collection_name(data_type, field_name)?;
        self.require_own_collection(data_type, field_name, &coll)
            .await?;

        let query = Query::select()
            .expr_as(Func::count(Expr::col(Asterisk)), Alias::new("count"))
            .from(self.table_ref(&coll))
            .to_owned();

        let row = self
            .db
            .query_one_raw(self.build(&query))
            .await
            .map_err(|e| VectorDBError::StorageError(e.to_string()))?;

        match row {
            Some(r) => {
                let count: i64 = r
                    .try_get("", "count")
                    .map_err(|e| VectorDBError::StorageError(e.to_string()))?;
                Ok(count as usize)
            }
            None => Ok(0),
        }
    }

    async fn list_collections(&self) -> VectorDBResult<Vec<(String, String)>> {
        let query = Query::select()
            .columns([VColl::DataType, VColl::FieldName])
            .from(self.registry())
            .order_by(VColl::CollectionName, Order::Asc)
            .to_owned();

        let rows = self
            .db
            .query_all_raw(self.build(&query))
            .await
            .map_err(|e| VectorDBError::StorageError(e.to_string()))?;

        let mut pairs = Vec::with_capacity(rows.len());
        for row in &rows {
            let dt: String = row
                .try_get("", "data_type")
                .map_err(|e| VectorDBError::StorageError(e.to_string()))?;
            let fn_: String = row
                .try_get("", "field_name")
                .map_err(|e| VectorDBError::StorageError(e.to_string()))?;
            pairs.push((dt, fn_));
        }
        Ok(pairs)
    }

    async fn list_point_ids(&self, data_type: &str, field_name: &str) -> VectorDBResult<Vec<Uuid>> {
        let coll = Self::collection_name(data_type, field_name)?;
        if !self.has_collection(data_type, field_name).await? {
            return Ok(vec![]);
        }
        let sql = format!("SELECT id FROM {}", self.qualified(&coll));
        let rows = match self
            .db
            .query_all_raw(Statement::from_string(DatabaseBackend::Postgres, sql))
            .await
            .map_err(|e| VectorDBError::StorageError(e.to_string()))
        {
            Ok(rows) => rows,
            // Dropped since `has_collection` (cached) said it exists.
            Err(e) if self.forget_if_missing(&coll, &e) => return Ok(vec![]),
            Err(e) => return Err(e),
        };
        rows.iter()
            .map(|row| {
                row.try_get::<Uuid>("", "id")
                    .map_err(|e| VectorDBError::StorageError(e.to_string()))
            })
            .collect()
    }

    async fn retrieve_points(
        &self,
        data_type: &str,
        field_name: &str,
        ids: &[Uuid],
    ) -> VectorDBResult<Vec<VectorPoint>> {
        let coll = Self::collection_name(data_type, field_name)?;
        if ids.is_empty() || !self.has_collection(data_type, field_name).await? {
            return Ok(vec![]);
        }
        let mut points = Vec::with_capacity(ids.len());
        for chunk in unique_ids(ids).chunks(ID_BATCH) {
            let sql = format!(
                "SELECT id, vector::real[] AS vector, metadata FROM {} WHERE id = ANY($1::uuid[])",
                self.qualified(&coll)
            );
            let values: Vec<sea_orm::Value> = vec![chunk.to_vec().into()];
            let rows = match self
                .db
                .query_all_raw(Statement::from_sql_and_values(
                    DatabaseBackend::Postgres,
                    &sql,
                    values,
                ))
                .await
                .map_err(|e| VectorDBError::StorageError(e.to_string()))
            {
                Ok(rows) => rows,
                // As `retrieve`: what the earlier chunks found is kept.
                Err(e) if self.forget_if_missing(&coll, &e) => return Ok(points),
                Err(e) => return Err(e),
            };
            for row in &rows {
                let result = Self::row_to_retrieve_result(row)?;
                let vector: Vec<f32> = row
                    .try_get("", "vector")
                    .map_err(|e| VectorDBError::StorageError(e.to_string()))?;
                points.push(VectorPoint {
                    id: result.id,
                    vector,
                    metadata: result.metadata,
                });
            }
        }
        Ok(points)
    }
}

// ---------------------------------------------------------------------------
// SeaORM migration — creates the `vector` extension and bookkeeping table.
// ---------------------------------------------------------------------------
mod migrator {
    use sea_orm_migration::prelude::*;

    pub struct Migrator;

    #[async_trait::async_trait]
    impl MigratorTrait for Migrator {
        /// Track applied migrations in a pgvector-specific bookkeeping table rather
        /// than the default `seaql_migrations`. In an "everything in one Postgres"
        /// deployment the core/relational migrator, this pgvector adapter and the
        /// graph adapter all point at the same database; if they shared the default
        /// table each would treat the others' versions as "applied but missing" and
        /// abort. See the `shared_db_migration_tests` module below.
        fn migration_table_name() -> DynIden {
            Alias::new("seaql_migrations_pgvector").into_iden()
        }

        fn migrations() -> Vec<Box<dyn MigrationTrait>> {
            vec![
                Box::new(CreatePgVectorExtension),
                Box::new(CreateSetNamesFunction),
            ]
        }
    }

    /// `cognee_vector_set_names(metadata)`: the NodeSet names of a point's
    /// `belongs_to_set` under `crate::node_filter`'s semantics — a bare string
    /// entry is its own name, an object contributes its `name` when that is a
    /// string, anything else (and a missing / non-array `belongs_to_set`)
    /// contributes nothing. IMMUTABLE, so each collection carries a GIN
    /// expression index over it and `search_similar_filtered` becomes an
    /// index lookup (`&&` for OR, `@>` for AND) instead of a
    /// `jsonb_array_elements` scan of every row.
    struct CreateSetNamesFunction;

    impl MigrationName for CreateSetNamesFunction {
        fn name(&self) -> &str {
            "m20260929_000001_create_set_names_function"
        }
    }

    #[async_trait::async_trait]
    impl MigrationTrait for CreateSetNamesFunction {
        async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
            manager
                .get_connection()
                .execute_unprepared(super::SET_NAMES_FUNCTION_DDL)
                .await?;
            Ok(())
        }

        async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
            manager
                .get_connection()
                .execute_unprepared("DROP FUNCTION IF EXISTS cognee_vector_set_names(jsonb)")
                .await?;
            Ok(())
        }
    }

    struct CreatePgVectorExtension;

    impl MigrationName for CreatePgVectorExtension {
        fn name(&self) -> &str {
            "m20250101_000001_create_pgvector_extension"
        }
    }

    #[async_trait::async_trait]
    impl MigrationTrait for CreatePgVectorExtension {
        async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
            let conn = manager.get_connection();

            conn.execute_unprepared("CREATE EXTENSION IF NOT EXISTS vector")
                .await?;

            conn.execute_unprepared(
                "CREATE TABLE IF NOT EXISTS _vector_collections (
                    collection_name TEXT PRIMARY KEY,
                    data_type       TEXT    NOT NULL,
                    field_name      TEXT    NOT NULL,
                    dimension       INTEGER NOT NULL,
                    created_at      TIMESTAMPTZ NOT NULL DEFAULT NOW()
                )",
            )
            .await?;

            Ok(())
        }

        async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
            let conn = manager.get_connection();
            conn.execute_unprepared("DROP TABLE IF EXISTS _vector_collections")
                .await?;
            conn.execute_unprepared("DROP EXTENSION IF EXISTS vector")
                .await?;
            Ok(())
        }
    }
}

// ---------------------------------------------------------------------------
// Shared-Postgres migration regression tests
//
// These run only when `PGVECTOR_TEST_URL` points at a live Postgres instance
// (with the `vector` extension) and are skipped otherwise. They live inline
// (rather than under `tests/`) so they can reuse the crate's own optional
// `sea-orm`/`sea-orm-migration` dependencies without forcing a heavy
// dev-dependency onto the default (feature-off) build.
//
// Each case provisions its OWN throwaway database via
// `cognee_test_utils::create_temp_postgres_db` and drops it again, so no
// `#[serial]` is needed. They used to share the `PGVECTOR_TEST_URL` database and
// call a `reset()` helper that dropped `_vector_collections` and the
// `seaql_migrations*` tables — which left the collection tables it did not know
// about (`UUID_f`, `Meta_f`, …) orphaned in the database, invisible to
// `list_collections`, and therefore undeletable by the integration suite's
// cleanup. The next `pgvector_integration` run against that server then failed
// with `relation "UUID_f" already exists`. That only became reachable in CI once
// both targets ran in one lane against one server, which is what surfaced it.
// ---------------------------------------------------------------------------
#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code — panics are acceptable failures"
)]
#[allow(
    clippy::disallowed_methods,
    reason = "tests drive configuration through the process env"
)]
mod shared_db_migration_tests {
    use super::PgVectorAdapter;
    use sea_orm::{ConnectionTrait, Database, Statement};
    use sea_orm_migration::prelude::*;

    fn test_url() -> Option<String> {
        std::env::var("PGVECTOR_TEST_URL")
            .ok()
            .filter(|v| !v.is_empty())
    }

    /// Run `body` against a throwaway database of this test's own, dropped again
    /// afterwards — even if `body` panics.
    ///
    /// Both cases below are about two migrators *coexisting inside one database*,
    /// so the isolation is at the database level and nothing inside it is reset.
    ///
    /// `body` runs on a spawned task so a failed assertion surfaces as a
    /// `JoinError` instead of unwinding past the drop. `TempPostgresDb::cleanup`
    /// is `async`, so it cannot be a `Drop` impl; without this the database would
    /// leak on every red run. The panic is re-raised unchanged afterwards, so
    /// libtest still reports the original failure and message. Mirrors
    /// `with_temp_db` in `crates/graph/src/pg_graph_adapter.rs`, which solved the
    /// same problem for the same helper.
    ///
    /// The one leak this cannot cover is a test hard-killed rather than unwound
    /// (a `SIGKILL`, or nextest's `slow-timeout` terminate-after), which no async
    /// cleanup can survive; the databases are uniquely named, so the fallback is
    /// dropping stragglers by hand.
    async fn with_temp_db<F, Fut>(what: &str, body: F)
    where
        F: FnOnce(String) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = ()> + Send + 'static,
    {
        let Some(base_url) = test_url() else {
            eprintln!("PGVECTOR_TEST_URL not set — skipping {what}");
            return;
        };
        let tmp = cognee_test_utils::create_temp_postgres_db(&base_url)
            .await
            .expect("PGVECTOR_TEST_URL is set, so CREATE DATABASE must succeed on that server");
        let outcome = tokio::spawn(body(tmp.url().to_string())).await;
        tmp.cleanup().await;
        if let Err(join_err) = outcome {
            // A `JoinError` here can only be a panic: the task is never aborted
            // and its handle is awaited immediately, so there is no cancellation
            // path. Assert that rather than leaning on it — `into_panic()` panics
            // on a cancelled task, which would replace the real failure with a
            // confusing one.
            assert!(
                join_err.is_panic(),
                "the {what} task was cancelled instead of panicking, which this helper never does: {join_err}"
            );
            std::panic::resume_unwind(join_err.into_panic());
        }
    }

    /// A stand-in for the downstream relational / auth migrator. It writes its
    /// versions into the DEFAULT `seaql_migrations` table — exactly what the core
    /// schema does in an all-Postgres deployment.
    struct RelationalMigrator;

    #[async_trait::async_trait]
    impl MigratorTrait for RelationalMigrator {
        fn migrations() -> Vec<Box<dyn MigrationTrait>> {
            vec![Box::new(RelBaseline), Box::new(RelAuth)]
        }
    }

    struct RelBaseline;
    impl MigrationName for RelBaseline {
        fn name(&self) -> &str {
            "m20260914_000001_baseline"
        }
    }
    #[async_trait::async_trait]
    impl MigrationTrait for RelBaseline {
        async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
            manager
                .get_connection()
                .execute_unprepared("CREATE TABLE IF NOT EXISTS rel_baseline_marker (id INT)")
                .await?;
            Ok(())
        }
        async fn down(&self, _manager: &SchemaManager) -> Result<(), DbErr> {
            Ok(())
        }
    }

    struct RelAuth;
    impl MigrationName for RelAuth {
        fn name(&self) -> &str {
            "m20260914_000002_auth"
        }
    }
    #[async_trait::async_trait]
    impl MigrationTrait for RelAuth {
        async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
            manager
                .get_connection()
                .execute_unprepared("CREATE TABLE IF NOT EXISTS rel_auth_marker (id INT)")
                .await?;
            Ok(())
        }
        async fn down(&self, _manager: &SchemaManager) -> Result<(), DbErr> {
            Ok(())
        }
    }

    /// Count rows in a bookkeeping table. Returns 0 **only** when the table does
    /// not exist; any other DB error panics so it fails the test rather than
    /// masquerading as an empty table (`table` is a fixed test literal, so
    /// interpolating it carries no injection risk).
    async fn version_count(db: &sea_orm::DatabaseConnection, table: &str) -> i64 {
        let exists = db
            .query_one_raw(Statement::from_string(
                db.get_database_backend(),
                format!("SELECT to_regclass('{table}') IS NOT NULL AS present"),
            ))
            .await
            .unwrap()
            .and_then(|row| row.try_get::<bool>("", "present").ok())
            .unwrap_or(false);
        if !exists {
            return 0;
        }
        let row = db
            .query_one_raw(Statement::from_string(
                db.get_database_backend(),
                format!("SELECT count(*) AS c FROM {table}"),
            ))
            .await
            .unwrap()
            .unwrap();
        row.try_get::<i64>("", "c").unwrap()
    }

    /// The relational migrator and the pgvector adapter migrator must coexist in
    /// one Postgres DB without colliding on the default `seaql_migrations` table.
    #[tokio::test]
    async fn pgvector_coexists_with_relational_migrator_in_shared_db() {
        with_temp_db("shared-DB migration test", |url| async move {
            let db = Database::connect(&url).await.unwrap();

            // 1. Relational / auth migrator runs first and populates the default
            //    `seaql_migrations` with versions the vector migrator does not own.
            RelationalMigrator::up(&db, None)
                .await
                .expect("relational migrator should succeed");
            assert_eq!(version_count(&db, "seaql_migrations").await, 2);

            // 2. Initialising the vector adapter against the SAME database must
            //    succeed. Before the fix it aborted with "Migration file of version
            //    'm20260914_000002_auth' is missing ...".
            let adapter = PgVectorAdapter::new(&url, 384).await;
            assert!(
                adapter.is_ok(),
                "PgVectorAdapter init must not collide with the relational \
                 seaql_migrations table; got: {:?}",
                adapter.err()
            );

            // 3. The vector migrator tracks its version in its OWN table and leaves
            //    the relational bookkeeping untouched.
            assert_eq!(version_count(&db, "seaql_migrations").await, 2);
            assert_eq!(version_count(&db, "seaql_migrations_pgvector").await, 2);

            // Hand the pooled connections back before the database is dropped, so
            // cleanup does not have to lean on `WITH (FORCE)`.
            drop(adapter);
            drop(db);
        })
        .await;
    }

    /// Upgrade path: a legacy pgvector row left in the default `seaql_migrations`
    /// by an older build must be purged so the core migrator no longer chokes.
    #[tokio::test]
    async fn pgvector_purges_legacy_row_from_default_table_on_upgrade() {
        with_temp_db("legacy-purge test", |url| async move {
            let db = Database::connect(&url).await.unwrap();

            // Simulate an older build that recorded the pgvector version into the
            // DEFAULT `seaql_migrations` table (aux-ran-before-core ordering).
            db.execute_raw(Statement::from_string(
                db.get_database_backend(),
                "CREATE TABLE seaql_migrations (version VARCHAR PRIMARY KEY, applied_at BIGINT NOT NULL)",
            ))
            .await
            .unwrap();
            db.execute_raw(Statement::from_string(
                db.get_database_backend(),
                "INSERT INTO seaql_migrations (version, applied_at) \
                 VALUES ('m20250101_000001_create_pgvector_extension', 0)",
            ))
            .await
            .unwrap();

            // Upgraded build initialises the vector adapter.
            let adapter = PgVectorAdapter::new(&url, 384)
                .await
                .expect("vector adapter should initialise on upgrade");

            // The stale vector row is gone, so the core/relational migrator can now
            // run against the default table without aborting.
            assert_eq!(
                version_count(&db, "seaql_migrations").await,
                0,
                "legacy pgvector row must be purged from the default seaql_migrations"
            );
            RelationalMigrator::up(&db, None)
                .await
                .expect("core migrator must not choke after legacy row is purged");

            drop(adapter);
            drop(db);
        })
        .await;
    }
}
