//! Embedded LanceDB vector store — the OSS default on non-Android targets.
//!
//! Each `(data_type, field_name)` pair maps to one LanceDB table named
//! `"{data_type}_{field_name}"` (matching `BruteForceVectorDB`'s naming so
//! a backend switch keeps existing on-disk data discoverable). Tables hold
//! three columns:
//!
//! | column     | Arrow type                        | semantics                |
//! |------------|-----------------------------------|--------------------------|
//! | `id`       | `FixedSizeBinary(16)`             | UUID bytes (primary key) |
//! | `vector`   | `FixedSizeList<Float32, dim>`     | embedding                |
//! | `metadata` | `Utf8`                            | JSON blob                |
//!
//! Persistence: the LanceDB `connect(uri).execute()` call points at a
//! filesystem directory (defaults to `{system_root_directory}/databases/cognee.lancedb`,
//! matching the Python SDK file layout — Python parity is intentional).
//! All writes go through LanceDB's transactional writer, so crashes mid-write
//! don't corrupt prior versions.

use std::borrow::Cow;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use arrow_array::{
    Array, FixedSizeBinaryArray, FixedSizeListArray, Float32Array, RecordBatch, StringArray,
    types::Float32Type,
};
use arrow_schema::{DataType, Field, Schema, SchemaRef};
use async_trait::async_trait;
use futures::TryStreamExt;
use lancedb::{
    DistanceType, connect,
    connection::Connection,
    query::{ExecutableQuery, QueryBase, Select},
};
use tokio::sync::RwLock;
use uuid::Uuid;

use crate::collection_vector_length::CollectionDimensions;
use crate::error::{VectorDBError, VectorDBResult};
use crate::models::{
    SearchResult, VectorPoint, dedup_points_by_id_cow, dedup_points_by_id_last_wins_cow,
    unique_ids, write_window_points,
};
use crate::vector_db_trait::VectorDB;
use crate::zero_norm::{warn_zero_norm_points, warn_zero_norm_query, warn_zero_norm_query_batch};
use cognee_utils::store_claim::StoreClaim;

/// Ids per `id IN (...)` predicate in [`VectorDB::score_by_ids`] and
/// [`VectorDB::score_by_ids_batch`] (Python's
/// `LanceDBAdapter.SCORE_ID_BATCH_SIZE`).
const SCORE_ID_BATCH: usize = 1000;

fn collection_name(data_type: &str, field_name: &str) -> String {
    format!("{data_type}_{field_name}")
}

fn map_lance_err(e: lancedb::Error) -> VectorDBError {
    VectorDBError::StorageError(format!("lancedb: {e}"))
}

/// Dimension of a `FixedSizeList<Float32, _>` field, or `None` if it's some
/// other type. Used when opening a pre-existing table to recover the dim.
fn dimension_from_schema(schema: &SchemaRef) -> Option<usize> {
    schema.field_with_name("vector").ok().and_then(|f| {
        if let DataType::FixedSizeList(_, dim) = f.data_type() {
            usize::try_from(*dim).ok()
        } else {
            None
        }
    })
}

fn build_schema(dimension: usize) -> SchemaRef {
    let vector_field = Arc::new(Field::new("item", DataType::Float32, true));
    Arc::new(Schema::new(vec![
        Field::new("id", DataType::FixedSizeBinary(16), false),
        Field::new(
            "vector",
            DataType::FixedSizeList(vector_field, dimension as i32),
            false,
        ),
        Field::new("metadata", DataType::Utf8, false),
    ]))
}

/// Rows per Arrow batch handed to one `table.add`: the shared
/// [`write_window_points`] rule.
///
/// Building one `RecordBatch` for a whole call held a full copy of every vector
/// for the duration of the write, on top of the caller's own, and a call can be
/// any size — cognify windows its writes to this same size, but other callers
/// need not (SDK-507). Chunking bounds it. The cost is one lance commit (and one
/// fragment) per chunk instead of one per call.
fn write_batch_rows(dimension: usize) -> usize {
    write_window_points(dimension)
}

/// Check every point before anything is written: a write is split across
/// several batches, so a bad point found mid-way would leave the earlier ones
/// committed and the ids they replaced already deleted.
fn validate_points(
    collection: &str,
    dimension: usize,
    points: &[VectorPoint],
) -> VectorDBResult<()> {
    if let Some(p) = points.iter().find(|p| p.vector.len() != dimension) {
        return Err(VectorDBError::DimensionMismatch {
            collection: collection.to_string(),
            expected: dimension,
            actual: p.vector.len(),
        });
    }

    // A zero-norm vector is accepted by the writer and then dropped by the
    // reader: lance scores it NaN and `KNNVectorDistanceExec` filters NaN rows
    // out, so the row exists on disk and never appears in a result.
    warn_zero_norm_points("lancedb", collection, points);
    Ok(())
}

/// Payload key LanceDB does not store: the `IndexSchema` `metadata` map
/// (`{"index_fields": ["text"]}`).
///
/// Python's LanceDB adapter builds its table schema with
/// `_build_data_point_schema(exclude_fields=["metadata"])`
/// (`LanceDBAdapter.py:1780-1816`), so its stored rows never carry the key,
/// while its pgvector adapter keeps it. The payload builders always emit it
/// (`cognee_models::index_schema_payload`); this adapter drops it on write, as
/// Python's does (SDK-1039, decision D2).
const UNSTORED_PAYLOAD_KEY: &str = "metadata";

/// A payload as this adapter stores it: every key but [`UNSTORED_PAYLOAD_KEY`].
/// Serialises the borrowed map in place rather than cloning it to remove a key.
struct StoredPayload<'a>(&'a HashMap<String, serde_json::Value>);

impl serde::Serialize for StoredPayload<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_map(
            self.0
                .iter()
                .filter(|(key, _)| key.as_str() != UNSTORED_PAYLOAD_KEY),
        )
    }
}

/// Build one `RecordBatch` from points already checked by [`validate_points`].
///
/// `metadata_overrides` replaces the metadata of the points it names, which is
/// how `index_points` writes merged dataset membership without cloning each
/// point — vector included — just to change one metadata key.
fn points_to_batch(
    schema: SchemaRef,
    dimension: usize,
    points: &[VectorPoint],
    metadata_overrides: &HashMap<Uuid, HashMap<String, serde_json::Value>>,
) -> VectorDBResult<RecordBatch> {
    let id_array = FixedSizeBinaryArray::try_from_iter(points.iter().map(|p| *p.id.as_bytes()))
        .map_err(|e| VectorDBError::StorageError(format!("id column build: {e}")))?;

    let vector_array = FixedSizeListArray::from_iter_primitive::<Float32Type, _, _>(
        points
            .iter()
            .map(|p| Some(p.vector.iter().map(|v| Some(*v)).collect::<Vec<_>>())),
        dimension as i32,
    );

    let metadata_array = StringArray::from(
        points
            .iter()
            .map(|p| {
                serde_json::to_string(&StoredPayload(
                    metadata_overrides.get(&p.id).unwrap_or(&p.metadata),
                ))
            })
            .collect::<Result<Vec<_>, _>>()?,
    );

    RecordBatch::try_new(
        schema,
        vec![
            Arc::new(id_array),
            Arc::new(vector_array),
            Arc::new(metadata_array),
        ],
    )
    .map_err(|e| VectorDBError::StorageError(format!("record batch build: {e}")))
}

/// `id IN (X'…', …)` over the ids' UUID bytes, as SQL hex literals. The one
/// place every id-scoped read, write and delete builds its predicate.
fn id_predicate<'a>(ids: impl IntoIterator<Item = &'a Uuid>) -> String {
    let id_values: Vec<String> = ids
        .into_iter()
        .map(|id| {
            let hex: String = id.as_bytes().iter().map(|b| format!("{b:02X}")).collect();
            format!("X'{hex}'")
        })
        .collect();
    format!("id IN ({})", id_values.join(", "))
}

/// Append `points` to `table` in batches of `rows_per_batch`, building each
/// batch only when it is written so at most one is alive at a time.
async fn write_points(
    table: &lancedb::Table,
    schema: SchemaRef,
    dimension: usize,
    points: &[VectorPoint],
    metadata_overrides: &HashMap<Uuid, HashMap<String, serde_json::Value>>,
    rows_per_batch: usize,
) -> VectorDBResult<()> {
    for chunk in points.chunks(rows_per_batch.max(1)) {
        let batch = points_to_batch(schema.clone(), dimension, chunk, metadata_overrides)?;
        table
            .add(vec![batch])
            .execute()
            .await
            .map_err(map_lance_err)?;
    }
    Ok(())
}

/// Decode `id` + `metadata` columns from plain (non-vector-search) query
/// batches into a map. Unlike [`search_results_from_batches`] this does not
/// expect a `_distance` column, so it works for `query().only_if(..)` reads.
/// Used to recover existing dataset membership before an upsert.
fn id_metadata_from_batches(
    batches: Vec<RecordBatch>,
) -> VectorDBResult<HashMap<Uuid, HashMap<String, serde_json::Value>>> {
    let mut out = HashMap::new();
    for batch in batches {
        let id_col = batch
            .column_by_name("id")
            .ok_or_else(|| VectorDBError::StorageError("missing id column".to_string()))?
            .as_any()
            .downcast_ref::<FixedSizeBinaryArray>()
            .ok_or_else(|| VectorDBError::StorageError("id column type mismatch".to_string()))?;
        let metadata_col = batch
            .column_by_name("metadata")
            .ok_or_else(|| VectorDBError::StorageError("missing metadata column".to_string()))?
            .as_any()
            .downcast_ref::<StringArray>()
            .ok_or_else(|| {
                VectorDBError::StorageError("metadata column type mismatch".to_string())
            })?;
        for row in 0..batch.num_rows() {
            let id = Uuid::from_slice(id_col.value(row))
                .map_err(|e| VectorDBError::StorageError(format!("id is not a valid UUID: {e}")))?;
            let metadata: HashMap<String, serde_json::Value> =
                serde_json::from_str(metadata_col.value(row))?;
            out.insert(id, metadata);
        }
    }
    Ok(out)
}

/// One stored row as [`VectorDB::score_by_ids_batch`] scores it locally.
struct StoredRow {
    id: Uuid,
    vector: Vec<f32>,
    metadata: HashMap<String, serde_json::Value>,
}

/// Decode a plain (non-`nearest_to`) query's `id`, `vector` and `metadata`
/// columns into [`StoredRow`]s.
fn stored_rows_from_batches(batches: Vec<RecordBatch>) -> VectorDBResult<Vec<StoredRow>> {
    let mut out = Vec::new();
    for batch in batches {
        let id_col = batch
            .column_by_name("id")
            .ok_or_else(|| VectorDBError::StorageError("missing id column".to_string()))?
            .as_any()
            .downcast_ref::<FixedSizeBinaryArray>()
            .ok_or_else(|| VectorDBError::StorageError("id column type mismatch".to_string()))?;
        let vector_col = batch
            .column_by_name("vector")
            .ok_or_else(|| VectorDBError::StorageError("missing vector column".to_string()))?
            .as_any()
            .downcast_ref::<FixedSizeListArray>()
            .ok_or_else(|| {
                VectorDBError::StorageError("vector column type mismatch".to_string())
            })?;
        let metadata_col = batch
            .column_by_name("metadata")
            .ok_or_else(|| VectorDBError::StorageError("missing metadata column".to_string()))?
            .as_any()
            .downcast_ref::<StringArray>()
            .ok_or_else(|| {
                VectorDBError::StorageError("metadata column type mismatch".to_string())
            })?;
        for row in 0..batch.num_rows() {
            let id = Uuid::from_slice(id_col.value(row))
                .map_err(|e| VectorDBError::StorageError(format!("id is not a valid UUID: {e}")))?;
            let values = vector_col.value(row);
            let vector = values
                .as_any()
                .downcast_ref::<Float32Array>()
                .ok_or_else(|| {
                    VectorDBError::StorageError("vector items are not Float32".to_string())
                })?
                .values()
                .to_vec();
            let metadata: HashMap<String, serde_json::Value> =
                serde_json::from_str(metadata_col.value(row))?;
            out.push(StoredRow {
                id,
                vector,
                metadata,
            });
        }
    }
    Ok(out)
}

/// LanceDB's cosine distance (`1 - x·y / (|x| |y|)`, lance-linalg's formula),
/// computed here for [`VectorDB::score_by_ids_batch`], or `None` where LanceDB
/// yields `NaN` — a zero-norm row or query, or a `NaN` component. Its exact
/// search drops such a row (`KNNVectorDistanceExec` filters `NaN`, see
/// [`crate::zero_norm`]), so `score_by_ids` never returns it and the batch
/// must not either. Accumulated in `f64`, so it agrees with the engine's `f32`
/// result to within its rounding.
fn lance_cosine_distance(row: &[f32], query: &[f32]) -> Option<f32> {
    let (mut dot, mut row_sq, mut query_sq) = (0.0f64, 0.0f64, 0.0f64);
    for (&x, &y) in row.iter().zip(query) {
        let (x, y) = (f64::from(x), f64::from(y));
        dot += x * y;
        row_sq += x * x;
        query_sq += y * y;
    }
    let distance = (1.0 - dot / (row_sq.sqrt() * query_sq.sqrt())) as f32;
    (!distance.is_nan()).then_some(distance)
}

/// Score `rows` against every query vector: one list per vector, in order,
/// with each id once at its nearest row (Python's `_nearest_per_id`: a table
/// can hold more than one row for an id), in the order the ids first appear.
fn score_rows_against_queries(
    rows: &[StoredRow],
    query_vectors: &[Cow<'_, [f32]>],
) -> Vec<Vec<SearchResult>> {
    query_vectors
        .iter()
        .map(|query_vector| {
            let mut nearest: Vec<SearchResult> = Vec::new();
            let mut position: HashMap<Uuid, usize> = HashMap::new();
            for row in rows {
                let Some(distance) = lance_cosine_distance(&row.vector, query_vector) else {
                    continue;
                };
                match position.get(&row.id) {
                    Some(&index) => {
                        if distance < nearest[index].distance {
                            nearest[index].distance = distance;
                            nearest[index].metadata = row.metadata.clone();
                        }
                    }
                    None => {
                        position.insert(row.id, nearest.len());
                        nearest.push(SearchResult {
                            id: row.id,
                            distance,
                            metadata: row.metadata.clone(),
                        });
                    }
                }
            }
            nearest
        })
        .collect()
}

fn search_results_from_batches(batches: Vec<RecordBatch>) -> VectorDBResult<Vec<SearchResult>> {
    let mut out = Vec::new();
    for batch in batches {
        let id_col = batch
            .column_by_name("id")
            .ok_or_else(|| VectorDBError::StorageError("missing id column".to_string()))?
            .as_any()
            .downcast_ref::<FixedSizeBinaryArray>()
            .ok_or_else(|| VectorDBError::StorageError("id column type mismatch".to_string()))?;

        let metadata_col = batch
            .column_by_name("metadata")
            .ok_or_else(|| VectorDBError::StorageError("missing metadata column".to_string()))?
            .as_any()
            .downcast_ref::<StringArray>()
            .ok_or_else(|| {
                VectorDBError::StorageError("metadata column type mismatch".to_string())
            })?;

        // LanceDB's `nearest_to` appends a `_distance` column with the
        // distance from the query (lower = closer for Cosine/L2), already in
        // ascending order. It is the `VectorDB` score as is — Python's
        // LanceDB adapter returns `_distance` unchanged too.
        let distance_col = batch
            .column_by_name("_distance")
            .ok_or_else(|| VectorDBError::StorageError("missing _distance column".to_string()))?
            .as_any()
            .downcast_ref::<Float32Array>()
            .ok_or_else(|| {
                VectorDBError::StorageError("_distance column type mismatch".to_string())
            })?;

        for row in 0..batch.num_rows() {
            let id_bytes = id_col.value(row);
            let id = Uuid::from_slice(id_bytes)
                .map_err(|e| VectorDBError::StorageError(format!("id is not a valid UUID: {e}")))?;

            let metadata: HashMap<String, serde_json::Value> =
                serde_json::from_str(metadata_col.value(row))?;

            // The engine's native cosine distance, unclamped: a float-noise
            // `-1e-7` for an identical vector is still the closest row.
            let distance = distance_col.value(row);

            out.push(SearchResult {
                id,
                distance,
                metadata,
            });
        }
    }
    Ok(out)
}

/// LanceDB-backed vector store.
///
/// One live adapter per store directory: [`LanceDbAdapter::new`] claims the
/// directory ([`StoreClaim`]) before it connects, so a second adapter on it —
/// in this process or another — fails with [`VectorDBError::StoreInUse`]
/// instead of writing next to the first (two LanceDB writers on one directory
/// keep separate write paths, and a dataset-membership union one makes can be
/// lost to the other's).
pub struct LanceDbAdapter {
    /// The connection and its claim, `None` once [`VectorDB::close`] took it.
    /// Every operation clones the `Arc` out for its whole duration, so the
    /// claim outlives a close until the last in-flight operation finishes (the
    /// Ladybug adapter's `OpenDatabase` pattern).
    store: std::sync::RwLock<Option<Arc<OpenStore>>>,
    /// Cached per-collection dimensions so we can rebuild Arrow schemas without
    /// re-opening each table on every write/search call.
    dimensions: Arc<RwLock<HashMap<String, usize>>>,
    /// `VECTOR_COLLECTION_DIMENSIONS`: the collections that keep only the
    /// first numbers of each vector (see [`Self::with_collection_dimensions`]).
    collection_dimensions: CollectionDimensions,
}

/// The LanceDB connection together with this process's claim on its
/// directory. Field order is load-bearing: the connection drops before the
/// claim lets a new open in.
struct OpenStore {
    connection: Connection,
    /// `None` for a store that is not a local directory (`memory://`, an
    /// object-store URI), which this process cannot share by path.
    claim: Option<StoreClaim>,
}

impl LanceDbAdapter {
    /// Open (or create) a LanceDB store at the given filesystem path, or
    /// URI.
    ///
    /// A local directory (a path, or a `file://` URI, which opens the path
    /// it names: [`cognee_utils::store_claim::local_store_path`]) is claimed
    /// first ([`StoreClaim::acquire_async`]):
    /// nothing is created or opened when this process already has it open
    /// (a live adapter, or a closed one whose in-flight operations have not
    /// finished within [`cognee_utils::store_claim::RELEASE_WAIT`]), or
    /// another process holds its lock file (`<path>.cognee-lock`).
    ///
    /// # Errors
    /// [`VectorDBError::StoreInUse`] as above; a storage error when the
    /// directory cannot be created or LanceDB cannot connect.
    pub async fn new(path: PathBuf) -> VectorDBResult<Self> {
        let uri = path.to_str().ok_or_else(|| {
            VectorDBError::StorageError(format!("lancedb path is not valid UTF-8: {path:?}"))
        })?;
        let (claim, uri) = match cognee_utils::store_claim::local_store_path(uri) {
            // `memory://`, an object store: nothing on this machine's disk
            // to share by path.
            None => (None, uri.to_string()),
            Some(local) => {
                // Waits (bounded) for a claim a closed adapter is still
                // releasing; a live one is refused at once, before anything
                // is created.
                let claim = StoreClaim::acquire_async(&local, "lancedb vector").await?;
                if let Some(parent) = local.parent()
                    && !parent.as_os_str().is_empty()
                {
                    std::fs::create_dir_all(parent)?;
                }
                let uri = local.to_str().ok_or_else(|| {
                    VectorDBError::StorageError(format!(
                        "lancedb path is not valid UTF-8: {local:?}"
                    ))
                })?;
                (Some(claim), uri.to_string())
            }
        };
        let connection = connect(&uri).execute().await.map_err(map_lance_err)?;
        Ok(Self {
            store: std::sync::RwLock::new(Some(Arc::new(OpenStore { connection, claim }))),
            dimensions: Arc::new(RwLock::new(HashMap::new())),
            collection_dimensions: CollectionDimensions::default(),
        })
    }

    /// The open store, for one operation to hold while it runs; an error once
    /// the adapter is closed.
    fn store(&self) -> VectorDBResult<Arc<OpenStore>> {
        // lock poison is unrecoverable for this adapter; report it like a close.
        let guard = self
            .store
            .read()
            .map_err(|_| VectorDBError::StorageError("lancedb store lock poisoned".to_string()))?;
        guard.as_ref().map(Arc::clone).ok_or_else(|| {
            VectorDBError::StorageError("lancedb vector database is closed".to_string())
        })
    }

    /// Apply `VECTOR_COLLECTION_DIMENSIONS` (Python's
    /// `collection_vector_length`): a collection it names is created at its
    /// length, every vector written to it is cut to the length it holds, and
    /// every query is cut the same way. A collection keeps the length it was
    /// created with; a write or a query to one the setting now gives another
    /// length is refused with [`VectorDBError::DimensionMismatch`]. Empty (the
    /// default), every collection keeps the embedding model's length.
    #[must_use]
    pub fn with_collection_dimensions(
        mut self,
        collection_dimensions: CollectionDimensions,
    ) -> Self {
        self.collection_dimensions = collection_dimensions;
        self
    }

    /// [`VectorDB::index_points`], with the write batch size overridable so
    /// tests can drive a multi-batch write without megabytes of vectors.
    /// `None` sizes batches by [`write_batch_rows`].
    async fn upsert_indexed_points(
        &self,
        data_type: &str,
        field_name: &str,
        points: &[VectorPoint],
        rows_per_batch: Option<usize>,
    ) -> VectorDBResult<()> {
        let store = self.store()?;
        if points.is_empty() {
            return Ok(());
        }
        let name = collection_name(data_type, field_name);
        let dimension = self.resolved_dimension(&name).await?;
        let schema = build_schema(dimension);
        let table = store
            .connection
            .open_table(&name)
            .execute()
            .await
            .map_err(map_lance_err)?;
        // Fold repeated ids first. This upsert is delete-then-add and the table
        // has no primary key, so a repeated id would land as several physical
        // rows sharing one id — the same input pgvector rejects outright.
        // Folding keeps the three adapters agreeing on one row per distinct id,
        // with the duplicates' dataset membership unioned rather than dropped.
        let points = dedup_points_by_id_cow(points);
        // Cut to the length the table holds, every point before any is
        // written (Python's `create_data_points`: `_require_length`, then
        // `shorten_vector`). A batch that disagrees with itself is a width
        // refusal here, not the raw path's text.
        let points = self
            .collection_dimensions
            .index_points_for(&name, &points, dimension)?;
        validate_points(&name, dimension, &points)?;

        // Upsert by id so re-indexing existing points replaces them.
        let predicate = id_predicate(points.iter().map(|p| &p.id));

        // Read the membership of any existing rows we're about to replace, then
        // union it into the incoming points. Point IDs are content-addressed, so
        // the same point is re-indexed once per dataset; a plain delete+add
        // would otherwise drop earlier datasets' `dataset_id` (cross-dataset
        // dedup bug). Mirrors the in-memory adapters and Python's union upsert.
        let stream = table
            .query()
            .only_if(predicate.clone())
            .execute()
            .await
            .map_err(map_lance_err)?;
        let batches: Vec<RecordBatch> = stream.try_collect().await.map_err(map_lance_err)?;
        let mut existing = id_metadata_from_batches(batches)?;

        // Only the points that already have a row change, and only in their
        // metadata — so carry the merged metadata alongside instead of cloning
        // every point, vector and all.
        let merged_metadata: HashMap<Uuid, HashMap<String, serde_json::Value>> = points
            .iter()
            .filter_map(|p| {
                let prev = VectorPoint {
                    id: p.id,
                    vector: Vec::new(),
                    metadata: existing.remove(&p.id)?,
                };
                let mut merged = VectorPoint {
                    id: p.id,
                    vector: Vec::new(),
                    metadata: p.metadata.clone(),
                };
                merged.merge_dataset_membership(&prev);
                Some((p.id, merged.metadata))
            })
            .collect();

        table
            .delete(predicate.as_str())
            .await
            .map_err(map_lance_err)?;
        let rows_per_batch = rows_per_batch.unwrap_or_else(|| write_batch_rows(dimension));
        write_points(
            &table,
            schema,
            dimension,
            &points,
            &merged_metadata,
            rows_per_batch,
        )
        .await
    }

    async fn cached_dimension(&self, table_name: &str) -> Option<usize> {
        self.dimensions.read().await.get(table_name).copied()
    }

    async fn resolved_dimension(&self, table_name: &str) -> VectorDBResult<usize> {
        let store = self.store()?;
        if let Some(dim) = self.cached_dimension(table_name).await {
            return Ok(dim);
        }
        let table = store
            .connection
            .open_table(table_name)
            .execute()
            .await
            .map_err(|e| match e {
                lancedb::Error::TableNotFound { .. } => {
                    VectorDBError::CollectionNotFound(table_name.to_string())
                }
                other => map_lance_err(other),
            })?;
        self.table_dimension(table_name, &table).await
    }

    /// The vector width of the already-open `table`, read from its schema
    /// (authoritative, never the cache) and cached for later writes.
    async fn table_dimension(
        &self,
        table_name: &str,
        table: &lancedb::Table,
    ) -> VectorDBResult<usize> {
        let schema = table.schema().await.map_err(map_lance_err)?;
        let dim = dimension_from_schema(&schema).ok_or_else(|| {
            VectorDBError::StorageError(format!(
                "table '{table_name}' has no FixedSizeList<Float32, _> vector column"
            ))
        })?;
        self.dimensions
            .write()
            .await
            .insert(table_name.to_string(), dim);
        Ok(dim)
    }

    /// `query_vector` cut for `table` (Python's `query_for_collection`), or a
    /// refusal of a query the table cannot take.
    ///
    /// Lance would otherwise answer a query of another width with an engine
    /// error of its own wording, or none at all on an empty table; this makes
    /// every search path refuse it the same way, as Python's
    /// `CollectionVectorLengthMismatchError` does. A collection
    /// `VECTOR_COLLECTION_DIMENSIONS` names gets the query's first numbers,
    /// made unit length again; with the setting empty the query is used as it
    /// is and must have the table's width. The width comes from the open
    /// table's schema, not the cache, so a table dropped and re-created at
    /// another width by another adapter on the same directory is judged by
    /// the width it has now.
    async fn query_for_table<'q>(
        &self,
        table_name: &str,
        table: &lancedb::Table,
        query_vector: &'q [f32],
    ) -> VectorDBResult<Cow<'q, [f32]>> {
        let stored = self.table_dimension(table_name, table).await?;
        self.collection_dimensions
            .query_for(table_name, query_vector, stored)
    }
}

#[async_trait]
impl VectorDB for LanceDbAdapter {
    /// Stop serving operations and let go of the directory: the connection is
    /// taken out, so every holder of this adapter fails its next call with
    /// "closed" instead of writing on. An operation already running keeps the
    /// store until it finishes; the claim is marked releasing, so a reopen of
    /// the directory in that window waits for it (bounded) instead of failing.
    /// Idempotent.
    async fn close(&self) -> VectorDBResult<()> {
        let taken = {
            let mut guard = self.store.write().map_err(|_| {
                VectorDBError::StorageError("lancedb store lock poisoned".to_string())
            })?;
            guard.take()
        };
        if let Some(store) = taken
            && let Some(claim) = &store.claim
        {
            claim.mark_releasing();
        }
        Ok(())
    }

    fn store_paths(&self) -> Vec<std::path::PathBuf> {
        // Poisoned or closed: nothing this adapter can still be asked about.
        let Ok(guard) = self.store.read() else {
            return Vec::new();
        };
        guard
            .as_ref()
            .and_then(|store| store.claim.as_ref())
            .map(|claim| claim.path().to_path_buf())
            .into_iter()
            .collect()
    }

    async fn create_collection(
        &self,
        data_type: &str,
        field_name: &str,
        dimension: usize,
    ) -> VectorDBResult<()> {
        let store = self.store()?;
        let name = collection_name(data_type, field_name);
        if self.has_collection(data_type, field_name).await? {
            // Idempotent: matches BruteForceVectorDB.create_collection semantics.
            return Ok(());
        }
        // A collection the setting names is created at its length.
        let dimension = self.collection_dimensions.length_for(&name, dimension);
        let schema = build_schema(dimension);
        store
            .connection
            .create_empty_table(&name, schema)
            .execute()
            .await
            .map_err(map_lance_err)?;
        self.dimensions.write().await.insert(name, dimension);
        Ok(())
    }

    async fn has_collection(&self, data_type: &str, field_name: &str) -> VectorDBResult<bool> {
        let store = self.store()?;
        let target = collection_name(data_type, field_name);
        let names = store
            .connection
            .table_names()
            .execute()
            .await
            .map_err(map_lance_err)?;
        Ok(names.iter().any(|n| n == &target))
    }

    async fn index_points(
        &self,
        data_type: &str,
        field_name: &str,
        points: &[VectorPoint],
    ) -> VectorDBResult<()> {
        self.upsert_indexed_points(data_type, field_name, points, None)
            .await
    }

    async fn upsert_raw_vectors(
        &self,
        data_type: &str,
        field_name: &str,
        points: &[VectorPoint],
    ) -> VectorDBResult<()> {
        let store = self.store()?;
        // Empty input is a no-op — must not touch `points[0]`.
        if points.is_empty() {
            return Ok(());
        }
        let name = collection_name(data_type, field_name);

        // Self-create the table when absent, at the collection's length for
        // the longest vector (nothing else ever creates a system-owned
        // collection like TruthCentroid_vector). `create_collection` is
        // idempotent, so a has_collection guard keeps the dimension we choose
        // here authoritative. The points are checked first, so a refused call
        // creates nothing (Python's `validate_raw_vector_points`).
        if !self.has_collection(data_type, field_name).await? {
            let length = self.collection_dimensions.create_length_for(&name, points);
            self.collection_dimensions
                .points_for(&name, points, length)?;
            self.create_collection(data_type, field_name, length)
                .await?;
        }
        let dimension = self.resolved_dimension(&name).await?;
        let schema = build_schema(dimension);
        let table = store
            .connection
            .open_table(&name)
            .execute()
            .await
            .map_err(map_lance_err)?;

        // By-id delete + add = full replace. Unlike `index_points`, we do NOT
        // read + union prior dataset membership; each raw point is written
        // verbatim (its id already scopes it) — hence the last-wins fold, which
        // still keeps a repeated id from landing as two physical rows.
        let points = dedup_points_by_id_last_wins_cow(points);
        // A raw vector may have the model's length or, copied from a
        // collection cut the same way, the collection's.
        let points = self
            .collection_dimensions
            .points_for(&name, &points, dimension)?;
        validate_points(&name, dimension, &points)?;
        let predicate = id_predicate(points.iter().map(|p| &p.id));
        table
            .delete(predicate.as_str())
            .await
            .map_err(map_lance_err)?;
        write_points(
            &table,
            schema,
            dimension,
            &points,
            &HashMap::new(),
            write_batch_rows(dimension),
        )
        .await
    }

    async fn search_similar(
        &self,
        data_type: &str,
        field_name: &str,
        query_vector: &[f32],
        top_k: usize,
    ) -> VectorDBResult<Vec<SearchResult>> {
        let store = self.store()?;
        let name = collection_name(data_type, field_name);
        warn_zero_norm_query("lancedb", &name, query_vector);
        let table = store
            .connection
            .open_table(&name)
            .execute()
            .await
            .map_err(|e| match e {
                lancedb::Error::TableNotFound { .. } => {
                    VectorDBError::CollectionNotFound(name.clone())
                }
                other => map_lance_err(other),
            })?;
        let query_vector = self.query_for_table(&name, &table, query_vector).await?;
        let stream = table
            .query()
            .limit(top_k)
            .nearest_to(query_vector.as_ref())
            .map_err(map_lance_err)?
            .distance_type(DistanceType::Cosine)
            .execute()
            .await
            .map_err(map_lance_err)?;
        let batches: Vec<RecordBatch> = stream.try_collect().await.map_err(map_lance_err)?;
        search_results_from_batches(batches)
    }

    async fn retrieve(
        &self,
        data_type: &str,
        field_name: &str,
        ids: &[Uuid],
    ) -> VectorDBResult<Vec<SearchResult>> {
        let store = self.store()?;
        // Avoid building an `id IN ()` predicate, which lance rejects as a
        // parse error; a missing collection returns `[]` below.
        if ids.is_empty() {
            return Ok(vec![]);
        }
        let name = collection_name(data_type, field_name);
        let table = match store.connection.open_table(&name).execute().await {
            Ok(t) => t,
            // Deliberate divergence from search_similar/collection_size: a
            // missing collection yields an empty result (Python-parity — see
            // the trait doc-comment on `retrieve`).
            Err(lancedb::Error::TableNotFound { .. }) => return Ok(vec![]),
            Err(other) => return Err(map_lance_err(other)),
        };
        // Same hex-literal `id IN (X'..', ...)` predicate the writer path
        // (index_points / delete_points) builds.
        let predicate = id_predicate(ids);
        let stream = table
            .query()
            .only_if(predicate)
            .execute()
            .await
            .map_err(map_lance_err)?;
        let batches: Vec<RecordBatch> = stream.try_collect().await.map_err(map_lance_err)?;
        // `id_metadata_from_batches` decodes a plain (non-`nearest_to`) query
        // with no `_distance` column, so `search_results_from_batches` cannot
        // be reused here. Any requested id absent from storage is naturally
        // dropped by the map — that is the missing-id behavior, for free.
        let id_map = id_metadata_from_batches(batches)?;
        Ok(id_map
            .into_iter()
            .map(|(id, metadata)| SearchResult {
                id,
                distance: 0.0,
                metadata,
            })
            .collect())
    }

    async fn score_by_ids(
        &self,
        data_type: &str,
        field_name: &str,
        ids: &[Uuid],
        query_vector: &[f32],
    ) -> VectorDBResult<Option<Vec<SearchResult>>> {
        let store = self.store()?;
        if ids.is_empty() {
            return Ok(Some(vec![]));
        }
        let name = collection_name(data_type, field_name);
        warn_zero_norm_query("lancedb", &name, query_vector);
        let table = match store.connection.open_table(&name).execute().await {
            Ok(t) => t,
            Err(lancedb::Error::TableNotFound { .. }) => return Ok(Some(vec![])),
            Err(other) => return Err(map_lance_err(other)),
        };
        let query_vector = self.query_for_table(&name, &table, query_vector).await?;
        let ids = unique_ids(ids);
        let mut out = Vec::with_capacity(ids.len());
        // Bounded `id IN (...)` predicates, as Python's `SCORE_ID_BATCH_SIZE`.
        for chunk in ids.chunks(SCORE_ID_BATCH) {
            let predicate = id_predicate(chunk);
            // A table can hold more than one row for an id, so the limit is
            // the number of matching rows, not of ids (Python's
            // `limit(max(1, count_rows(where)))`).
            let matching = table
                .count_rows(Some(predicate.clone()))
                .await
                .map_err(map_lance_err)?;
            // Prefilter (the vector-query default) and bypass the ANN index, so
            // an indexed table still scores every requested row, including
            // neighbours far from the query.
            let stream = table
                .query()
                .only_if(predicate)
                .nearest_to(query_vector.as_ref())
                .map_err(map_lance_err)?
                .distance_type(DistanceType::Cosine)
                .bypass_vector_index()
                .limit(matching.max(1))
                .execute()
                .await
                .map_err(map_lance_err)?;
            let batches: Vec<RecordBatch> = stream.try_collect().await.map_err(map_lance_err)?;
            // Rows come nearest first: keep each id's first, i.e. nearest, row
            // (Python's `nearest.setdefault`).
            let mut seen = std::collections::HashSet::with_capacity(chunk.len());
            out.extend(
                search_results_from_batches(batches)?
                    .into_iter()
                    .filter(|result| seen.insert(result.id)),
            );
        }
        Ok(Some(out))
    }

    /// Python's `LanceDBAdapter.score_by_ids_batch`: the requested rows are
    /// fetched once (one filtered scan per id chunk) and every vector is
    /// scored locally, so a batch costs about one `score_by_ids` instead of
    /// one per vector — the `id IN (...)` filter is the cost on a fragmented
    /// table. The distances are lance-linalg's cosine formula
    /// ([`lance_cosine_distance`]), with its `NaN` rows dropped as the engine
    /// drops them.
    async fn score_by_ids_batch(
        &self,
        data_type: &str,
        field_name: &str,
        ids: &[Uuid],
        query_vectors: &[Vec<f32>],
    ) -> VectorDBResult<Option<Vec<Vec<SearchResult>>>> {
        let store = self.store()?;
        if ids.is_empty() || query_vectors.is_empty() {
            return Ok(Some(vec![Vec::new(); query_vectors.len()]));
        }
        let name = collection_name(data_type, field_name);
        warn_zero_norm_query_batch("lancedb", &name, query_vectors);
        let table = match store.connection.open_table(&name).execute().await {
            Ok(t) => t,
            Err(lancedb::Error::TableNotFound { .. }) => {
                return Ok(Some(vec![Vec::new(); query_vectors.len()]));
            }
            Err(other) => return Err(map_lance_err(other)),
        };
        // Every vector cut for the table, or the whole batch refused.
        let stored = self.table_dimension(&name, &table).await?;
        let query_vectors = query_vectors
            .iter()
            .map(|q| self.collection_dimensions.query_for(&name, q, stored))
            .collect::<VectorDBResult<Vec<_>>>()?;
        let mut rows = Vec::new();
        for chunk in unique_ids(ids).chunks(SCORE_ID_BATCH) {
            let stream = table
                .query()
                .only_if(id_predicate(chunk))
                .execute()
                .await
                .map_err(map_lance_err)?;
            let batches: Vec<RecordBatch> = stream.try_collect().await.map_err(map_lance_err)?;
            rows.extend(stored_rows_from_batches(batches)?);
        }
        Ok(Some(score_rows_against_queries(&rows, &query_vectors)))
    }

    async fn delete_collection(&self, data_type: &str, field_name: &str) -> VectorDBResult<()> {
        let store = self.store()?;
        let name = collection_name(data_type, field_name);
        match store.connection.drop_table(&name, &[]).await {
            Ok(()) => {
                self.dimensions.write().await.remove(&name);
                Ok(())
            }
            Err(lancedb::Error::TableNotFound { .. }) => Ok(()),
            Err(other) => Err(map_lance_err(other)),
        }
    }

    async fn delete_points(
        &self,
        data_type: &str,
        field_name: &str,
        point_ids: &[Uuid],
    ) -> VectorDBResult<()> {
        let store = self.store()?;
        if point_ids.is_empty() {
            return Ok(());
        }
        let name = collection_name(data_type, field_name);
        let table = store
            .connection
            .open_table(&name)
            .execute()
            .await
            .map_err(|e| match e {
                lancedb::Error::TableNotFound { .. } => {
                    VectorDBError::CollectionNotFound(name.clone())
                }
                other => map_lance_err(other),
            })?;
        let predicate = id_predicate(point_ids);
        table
            .delete(predicate.as_str())
            .await
            .map_err(map_lance_err)?;
        Ok(())
    }

    async fn collection_size(&self, data_type: &str, field_name: &str) -> VectorDBResult<usize> {
        let store = self.store()?;
        let name = collection_name(data_type, field_name);
        let table = store
            .connection
            .open_table(&name)
            .execute()
            .await
            .map_err(|e| match e {
                lancedb::Error::TableNotFound { .. } => {
                    VectorDBError::CollectionNotFound(name.clone())
                }
                other => map_lance_err(other),
            })?;
        table.count_rows(None).await.map_err(map_lance_err)
    }

    async fn list_collections(&self) -> VectorDBResult<Vec<(String, String)>> {
        let store = self.store()?;
        let names = store
            .connection
            .table_names()
            .execute()
            .await
            .map_err(map_lance_err)?;
        Ok(names
            .into_iter()
            .filter_map(|n| {
                n.find('_')
                    .map(|i| (n[..i].to_string(), n[i + 1..].to_string()))
            })
            .collect())
    }

    async fn list_point_ids(&self, data_type: &str, field_name: &str) -> VectorDBResult<Vec<Uuid>> {
        let store = self.store()?;
        let name = collection_name(data_type, field_name);
        let table = match store.connection.open_table(&name).execute().await {
            Ok(t) => t,
            Err(lancedb::Error::TableNotFound { .. }) => return Ok(vec![]),
            Err(other) => return Err(map_lance_err(other)),
        };
        // The id column only: no payload or vector is read.
        let stream = table
            .query()
            .select(Select::columns(&["id"]))
            .execute()
            .await
            .map_err(map_lance_err)?;
        let batches: Vec<RecordBatch> = stream.try_collect().await.map_err(map_lance_err)?;
        let mut ids = Vec::new();
        for batch in batches {
            let id_col = batch
                .column_by_name("id")
                .ok_or_else(|| VectorDBError::StorageError("missing id column".to_string()))?
                .as_any()
                .downcast_ref::<FixedSizeBinaryArray>()
                .ok_or_else(|| {
                    VectorDBError::StorageError("id column type mismatch".to_string())
                })?;
            for row in 0..batch.num_rows() {
                ids.push(Uuid::from_slice(id_col.value(row)).map_err(|e| {
                    VectorDBError::StorageError(format!("id is not a valid UUID: {e}"))
                })?);
            }
        }
        Ok(ids)
    }

    async fn retrieve_points(
        &self,
        data_type: &str,
        field_name: &str,
        ids: &[Uuid],
    ) -> VectorDBResult<Vec<VectorPoint>> {
        let store = self.store()?;
        // No `id IN ()` predicate, which lance rejects; as `retrieve`.
        if ids.is_empty() {
            return Ok(vec![]);
        }
        let name = collection_name(data_type, field_name);
        let table = match store.connection.open_table(&name).execute().await {
            Ok(t) => t,
            Err(lancedb::Error::TableNotFound { .. }) => return Ok(vec![]),
            Err(other) => return Err(map_lance_err(other)),
        };
        let mut points = Vec::with_capacity(ids.len());
        for chunk in unique_ids(ids).chunks(SCORE_ID_BATCH) {
            let stream = table
                .query()
                .only_if(id_predicate(chunk))
                .execute()
                .await
                .map_err(map_lance_err)?;
            let batches: Vec<RecordBatch> = stream.try_collect().await.map_err(map_lance_err)?;
            points.extend(
                stored_rows_from_batches(batches)?
                    .into_iter()
                    .map(|row| VectorPoint {
                        id: row.id,
                        vector: row.vector,
                        metadata: row.metadata,
                    }),
            );
        }
        Ok(points)
    }
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::unwrap_used,
        clippy::expect_used,
        reason = "test code — panics are acceptable"
    )]
    use super::*;
    use crate::CollectionDimensions;
    use serde_json::json;
    use tempfile::tempdir;

    fn point(id: Uuid, vector: Vec<f32>, kind: &str) -> VectorPoint {
        VectorPoint::new(id, vector).with_metadata("kind", json!(kind))
    }

    async fn fresh_adapter() -> (LanceDbAdapter, tempfile::TempDir) {
        let dir = tempdir().unwrap();
        let path = dir.path().join("store.lance");
        let adapter = LanceDbAdapter::new(path).await.unwrap();
        (adapter, dir)
    }

    #[tokio::test]
    async fn create_and_has_collection_roundtrip() {
        let (adapter, _dir) = fresh_adapter().await;
        assert!(!adapter.has_collection("Chunk", "text").await.unwrap());
        adapter.create_collection("Chunk", "text", 4).await.unwrap();
        assert!(adapter.has_collection("Chunk", "text").await.unwrap());
        // Idempotent.
        adapter.create_collection("Chunk", "text", 4).await.unwrap();
    }

    /// `list_point_ids` lists every row of a collection, and none of a
    /// collection that does not exist (Python's `get_data_point_ids`).
    #[tokio::test]
    async fn list_point_ids_lists_every_row() {
        let (adapter, _dir) = fresh_adapter().await;
        assert!(
            adapter
                .list_point_ids("Chunk", "text")
                .await
                .unwrap()
                .is_empty()
        );
        let ids: Vec<Uuid> = (0..2500).map(|_| Uuid::new_v4()).collect();
        let points: Vec<VectorPoint> = ids
            .iter()
            .map(|id| point(*id, vec![1.0, 0.0, 0.0], "row"))
            .collect();
        adapter.create_collection("Chunk", "text", 3).await.unwrap();
        adapter
            .index_points("Chunk", "text", &points)
            .await
            .unwrap();

        let mut listed = adapter.list_point_ids("Chunk", "text").await.unwrap();
        listed.sort();
        let mut expected = ids.clone();
        expected.sort();
        assert_eq!(listed, expected);
    }

    /// `retrieve_points` returns each row's stored vector with its payload.
    #[tokio::test]
    async fn retrieve_points_returns_vectors_and_payloads() {
        let (adapter, _dir) = fresh_adapter().await;
        assert!(
            adapter
                .retrieve_points("Chunk", "text", &[Uuid::new_v4()])
                .await
                .unwrap()
                .is_empty()
        );
        let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
        adapter.create_collection("Chunk", "text", 3).await.unwrap();
        adapter
            .index_points(
                "Chunk",
                "text",
                &[
                    point(a, vec![1.0, 0.0, 0.0], "a"),
                    point(b, vec![0.0, 1.0, 0.0], "b"),
                ],
            )
            .await
            .unwrap();
        assert!(
            adapter
                .retrieve_points("Chunk", "text", &[])
                .await
                .unwrap()
                .is_empty()
        );
        let points = adapter
            .retrieve_points("Chunk", "text", &[a, Uuid::new_v4()])
            .await
            .unwrap();
        assert_eq!(points.len(), 1);
        assert_eq!(points[0].id, a);
        assert_eq!(points[0].vector, vec![1.0, 0.0, 0.0]);
        assert_eq!(points[0].metadata.get("kind"), Some(&json!("a")));
    }

    #[tokio::test]
    async fn index_and_search_finds_closest_point() {
        let (adapter, _dir) = fresh_adapter().await;
        adapter.create_collection("Chunk", "text", 3).await.unwrap();

        let target = Uuid::new_v4();
        let other = Uuid::new_v4();
        let points = vec![
            point(target, vec![1.0, 0.0, 0.0], "target"),
            point(other, vec![0.0, 1.0, 0.0], "other"),
        ];
        adapter
            .index_points("Chunk", "text", &points)
            .await
            .unwrap();

        let results = adapter
            .search_similar("Chunk", "text", &[1.0, 0.0, 0.0], 2)
            .await
            .unwrap();
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].id, target, "nearest point should be the target");
        assert_eq!(results[0].metadata.get("kind").unwrap(), &json!("target"));
        // Cosine distance from target to itself ~= 0; the orthogonal one ~= 1.
        assert!(results[0].distance.abs() < 0.01, "{}", results[0].distance);
        assert!(
            (results[1].distance - 1.0).abs() < 0.01,
            "{}",
            results[1].distance
        );
    }

    #[tokio::test]
    async fn upsert_unions_dataset_membership_across_datasets() {
        // Regression for the cross-dataset dedup bug: re-indexing the same
        // content-addressed id under a second dataset must not drop the first
        // dataset's membership. After A then B, `dataset_ids` must hold both.
        let (adapter, _dir) = fresh_adapter().await;
        adapter
            .create_collection("DocumentChunk", "text", 3)
            .await
            .unwrap();

        let content_id = Uuid::new_v5(&Uuid::NAMESPACE_OID, b"shared content");
        let dataset_a = Uuid::new_v4();
        let dataset_b = Uuid::new_v4();
        let vector = vec![1.0, 0.0, 0.0];

        let p_a = VectorPoint::new(content_id, vector.clone())
            .with_metadata("dataset_id", json!(dataset_a.to_string()));
        let p_b = VectorPoint::new(content_id, vector.clone())
            .with_metadata("dataset_id", json!(dataset_b.to_string()));

        adapter
            .index_points("DocumentChunk", "text", &[p_a])
            .await
            .unwrap();
        adapter
            .index_points("DocumentChunk", "text", &[p_b])
            .await
            .unwrap();

        // One physical row (content-addressed dedup) ...
        assert_eq!(
            adapter
                .collection_size("DocumentChunk", "text")
                .await
                .unwrap(),
            1
        );
        // ... carrying membership in BOTH datasets.
        let results = adapter
            .search_similar("DocumentChunk", "text", &vector, 5)
            .await
            .unwrap();
        let members: Vec<String> = results[0]
            .metadata
            .get(crate::DATASET_IDS_KEY)
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        assert!(
            members.contains(&dataset_a.to_string()) && members.contains(&dataset_b.to_string()),
            "expected both datasets in membership, got {members:?}"
        );
    }

    /// SDK-1039 D2: Python's LanceDB rows have no `metadata` key, so this
    /// adapter drops the `IndexSchema` `metadata` map on write — on the merge
    /// path (an existing row) and the plain one alike — and keeps every other key.
    #[tokio::test]
    async fn index_points_does_not_store_the_metadata_key() {
        let (adapter, _dir) = fresh_adapter().await;
        adapter
            .create_collection("DocumentChunk", "text", 3)
            .await
            .unwrap();
        let id = Uuid::new_v4();
        let p = VectorPoint::new(id, vec![1.0, 0.0, 0.0])
            .with_metadata("text", json!("hello"))
            .with_metadata("type", json!("IndexSchema"))
            .with_metadata("metadata", json!({"index_fields": ["text"]}))
            .with_metadata("dataset_id", json!(Uuid::new_v4().to_string()));

        for _ in 0..2 {
            adapter
                .index_points("DocumentChunk", "text", std::slice::from_ref(&p))
                .await
                .unwrap();
            let stored = adapter
                .retrieve("DocumentChunk", "text", &[id])
                .await
                .unwrap();
            assert_eq!(stored.len(), 1);
            let payload = &stored[0].metadata;
            assert!(!payload.contains_key("metadata"), "{payload:?}");
            assert_eq!(payload.get("text"), Some(&json!("hello")));
            assert_eq!(payload.get("type"), Some(&json!("IndexSchema")));
            assert!(payload.contains_key("dataset_id"));
        }
    }

    /// Golden check against rows a real Python run stored (SDK-1039, part B):
    /// a payload built by `index_schema_payload` for each cognify collection
    /// lands in LanceDB with exactly Python's LanceDB key set, plus the
    /// Rust-only `dataset_id`.
    #[tokio::test]
    async fn stored_index_schema_rows_match_python_lancedb_rows() {
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../cognify/tests/fixtures/index_schema/python_lancedb_payloads.json"
        ))
        .unwrap();
        let collections = fixture["collections"].as_object().unwrap();
        assert!(!collections.is_empty());

        let (adapter, _dir) = fresh_adapter().await;
        for (collection, python_row) in collections {
            let (data_type, field) = collection.split_once('_').unwrap();
            adapter
                .create_collection(data_type, field, 3)
                .await
                .unwrap();
            let source = cognee_models::DataPoint::new(data_type, None);
            let payload = cognee_models::index_schema_payload(
                &source,
                "text".to_string(),
                &cognee_models::IndexRefs::default(),
                Some(Uuid::new_v4()),
            );
            let point = VectorPoint {
                id: source.id,
                vector: vec![1.0, 0.0, 0.0],
                metadata: payload,
            };
            adapter
                .index_points(data_type, field, std::slice::from_ref(&point))
                .await
                .unwrap();

            let stored = adapter
                .retrieve(data_type, field, &[source.id])
                .await
                .unwrap();
            let mut stored_keys: Vec<&str> =
                stored[0].metadata.keys().map(String::as_str).collect();
            stored_keys.sort_unstable();
            let mut python_keys: Vec<&str> = python_row
                .as_object()
                .unwrap()
                .keys()
                .map(String::as_str)
                .chain(cognee_models::RUST_ONLY_PAYLOAD_KEYS.iter().copied())
                .collect();
            python_keys.sort_unstable();
            assert_eq!(stored_keys, python_keys, "{collection}");
        }
    }

    #[tokio::test]
    async fn collection_size_reports_row_count() {
        let (adapter, _dir) = fresh_adapter().await;
        adapter.create_collection("Chunk", "text", 2).await.unwrap();
        let points = vec![
            point(Uuid::new_v4(), vec![0.0, 1.0], "a"),
            point(Uuid::new_v4(), vec![1.0, 0.0], "b"),
        ];
        adapter
            .index_points("Chunk", "text", &points)
            .await
            .unwrap();
        assert_eq!(adapter.collection_size("Chunk", "text").await.unwrap(), 2);
    }

    #[tokio::test]
    async fn delete_points_removes_by_id() {
        let (adapter, _dir) = fresh_adapter().await;
        adapter.create_collection("Chunk", "text", 2).await.unwrap();
        let keep = Uuid::new_v4();
        let drop = Uuid::new_v4();
        adapter
            .index_points(
                "Chunk",
                "text",
                &[
                    point(keep, vec![1.0, 0.0], "keep"),
                    point(drop, vec![0.0, 1.0], "drop"),
                ],
            )
            .await
            .unwrap();

        adapter
            .delete_points("Chunk", "text", &[drop])
            .await
            .unwrap();

        assert_eq!(adapter.collection_size("Chunk", "text").await.unwrap(), 1);
        let results = adapter
            .search_similar("Chunk", "text", &[0.0, 1.0], 5)
            .await
            .unwrap();
        assert!(results.iter().all(|r| r.id != drop));
    }

    /// Pins the hazard the zero-norm warnings exist for: LanceDB accepts a
    /// zero-norm vector and then never returns it.
    ///
    /// Cosine distance is `1 - xy/(|x|.|y|)`, so a zero-norm operand yields
    /// NaN, and lance's `KNNVectorDistanceExec` masks NaN rows out. The row is
    /// therefore on disk (`collection_size` counts it) and absent from every
    /// result — no error, no signal. If this test ever goes red because the
    /// zero row *is* returned, lance changed its NaN handling and the warning
    /// text in `crate::zero_norm` needs revisiting.
    #[tokio::test]
    async fn zero_norm_points_are_stored_but_never_returned() {
        let (adapter, _dir) = fresh_adapter().await;
        adapter.create_collection("Chunk", "text", 2).await.unwrap();
        let real = Uuid::new_v4();
        let zero = Uuid::new_v4();
        adapter
            .index_points(
                "Chunk",
                "text",
                &[
                    point(real, vec![1.0, 0.0], "real"),
                    point(zero, vec![0.0, 0.0], "zero"),
                ],
            )
            .await
            .unwrap();

        // Both rows are persisted.
        assert_eq!(adapter.collection_size("Chunk", "text").await.unwrap(), 2);

        // A generous top_k cannot surface the zero-norm row.
        let results = adapter
            .search_similar("Chunk", "text", &[1.0, 0.0], 100)
            .await
            .unwrap();
        assert_eq!(
            results.len(),
            1,
            "expected only the non-zero point, got {results:?}"
        );
        assert_eq!(results[0].id, real);

        // And a zero-norm *query* cannot rank anything at all, even though the
        // collection holds a perfectly good point.
        let none = adapter
            .search_similar("Chunk", "text", &[0.0, 0.0], 100)
            .await
            .unwrap();
        assert!(
            none.is_empty(),
            "a zero-norm query should match nothing, got {none:?}"
        );
    }

    #[tokio::test]
    async fn index_points_replaces_existing_id() {
        let (adapter, _dir) = fresh_adapter().await;
        adapter.create_collection("Chunk", "text", 2).await.unwrap();
        let id = Uuid::new_v4();
        adapter
            .index_points("Chunk", "text", &[point(id, vec![1.0, 0.0], "v1")])
            .await
            .unwrap();
        adapter
            .index_points("Chunk", "text", &[point(id, vec![0.0, 1.0], "v2")])
            .await
            .unwrap();
        assert_eq!(adapter.collection_size("Chunk", "text").await.unwrap(), 1);

        let results = adapter
            .search_similar("Chunk", "text", &[0.0, 1.0], 1)
            .await
            .unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].id, id);
        assert_eq!(results[0].metadata.get("kind").unwrap(), &json!("v2"));
    }

    /// Parity with the pgvector in-batch duplicate-id fix. LanceDB tables have
    /// no primary key and this upsert is delete-then-add, so before the fold an
    /// id repeated in one call landed as several physical rows sharing that id
    /// — no error, just a silently corrupt table — where pgvector aborted the
    /// statement outright. Both must now end at one row per distinct id with
    /// the duplicates' dataset membership unioned.
    #[tokio::test]
    async fn index_points_folds_ids_repeated_within_one_batch() {
        let (adapter, _dir) = fresh_adapter().await;
        adapter.create_collection("Chunk", "text", 2).await.unwrap();

        let id = Uuid::new_v4();
        let other = Uuid::new_v4();
        let tagged = |id: Uuid, ds: &str| {
            point(id, vec![1.0, 0.0], "v1").with_metadata("dataset_id", json!(ds))
        };
        adapter
            .index_points(
                "Chunk",
                "text",
                &[
                    tagged(id, "ds-a"),
                    tagged(other, "ds-a"),
                    tagged(id, "ds-b"),
                    tagged(id, "ds-c"),
                ],
            )
            .await
            .unwrap();

        assert_eq!(
            adapter.collection_size("Chunk", "text").await.unwrap(),
            2,
            "three occurrences of one id must not become three rows"
        );

        let rows = adapter.retrieve("Chunk", "text", &[id]).await.unwrap();
        assert_eq!(rows.len(), 1);
        let members: Vec<String> = rows[0]
            .metadata
            .get(crate::models::DATASET_IDS_KEY)
            .and_then(|v| v.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        assert_eq!(members, vec!["ds-a", "ds-b", "ds-c"]);
    }

    #[tokio::test]
    async fn delete_collection_drops_table_and_is_idempotent() {
        let (adapter, _dir) = fresh_adapter().await;
        adapter.create_collection("Chunk", "text", 2).await.unwrap();
        assert!(adapter.has_collection("Chunk", "text").await.unwrap());
        adapter.delete_collection("Chunk", "text").await.unwrap();
        assert!(!adapter.has_collection("Chunk", "text").await.unwrap());
        // Idempotent on a missing table.
        adapter.delete_collection("Chunk", "text").await.unwrap();
    }

    #[tokio::test]
    async fn list_and_prune_collections() {
        let (adapter, _dir) = fresh_adapter().await;
        adapter.create_collection("Chunk", "text", 2).await.unwrap();
        adapter
            .create_collection("Entity", "name", 2)
            .await
            .unwrap();

        let mut listed: Vec<_> = adapter.list_collections().await.unwrap();
        listed.sort();
        assert_eq!(
            listed,
            vec![
                ("Chunk".to_string(), "text".to_string()),
                ("Entity".to_string(), "name".to_string()),
            ]
        );

        adapter.prune().await.unwrap();
        assert_eq!(adapter.list_collections().await.unwrap().len(), 0);
    }

    #[tokio::test]
    async fn dimension_mismatch_returns_error() {
        let (adapter, _dir) = fresh_adapter().await;
        adapter.create_collection("Chunk", "text", 3).await.unwrap();
        let err = adapter
            .index_points(
                "Chunk",
                "text",
                &[point(Uuid::new_v4(), vec![1.0, 0.0], "bad")],
            )
            .await
            .unwrap_err();
        assert!(
            matches!(
                err,
                VectorDBError::DimensionMismatch {
                    expected: 3,
                    actual: 2,
                    ..
                }
            ),
            "expected DimensionMismatch, got {err:?}"
        );
    }

    #[tokio::test]
    async fn retrieve_returns_matching_points_only() {
        let (adapter, _dir) = fresh_adapter().await;
        adapter.create_collection("Chunk", "text", 2).await.unwrap();
        let id1 = Uuid::new_v4();
        let id2 = Uuid::new_v4();
        let id3 = Uuid::new_v4();
        adapter
            .index_points(
                "Chunk",
                "text",
                &[
                    point(id1, vec![1.0, 0.0], "a"),
                    point(id2, vec![0.0, 1.0], "b"),
                    point(id3, vec![1.0, 1.0], "c"),
                ],
            )
            .await
            .unwrap();

        let unknown = Uuid::new_v4();
        // Duplicated id + a nonexistent id in the same call.
        let results = adapter
            .retrieve("Chunk", "text", &[id1, id1, id2, unknown])
            .await
            .unwrap();

        let ids: std::collections::HashSet<Uuid> = results.iter().map(|r| r.id).collect();
        assert_eq!(ids, [id1, id2].into_iter().collect());
        for r in &results {
            assert_eq!(r.distance, 0.0, "retrieve always sets distance to 0.0");
        }
        let r1 = results.iter().find(|r| r.id == id1).unwrap();
        assert_eq!(r1.metadata.get("kind").unwrap(), &json!("a"));
    }

    /// Scores every requested row, including one far from the query, and
    /// returns `search_similar`'s cosine-distance scale.
    #[tokio::test]
    async fn score_by_ids_scores_requested_rows_only() {
        let (adapter, _dir) = fresh_adapter().await;
        adapter.create_collection("Chunk", "text", 2).await.unwrap();
        let near = Uuid::new_v4();
        let far = Uuid::new_v4();
        let other = Uuid::new_v4();
        adapter
            .index_points(
                "Chunk",
                "text",
                &[
                    point(near, vec![0.6, 0.8], "a"),
                    point(far, vec![-1.0, 0.0], "b"),
                    point(other, vec![1.0, 0.0], "c"),
                ],
            )
            .await
            .unwrap();

        let scored = adapter
            .score_by_ids("Chunk", "text", &[near, far, Uuid::new_v4()], &[1.0, 0.0])
            .await
            .unwrap()
            .unwrap();
        let by_id: std::collections::HashMap<Uuid, f32> =
            scored.iter().map(|r| (r.id, r.distance)).collect();
        assert_eq!(by_id.len(), 2, "{by_id:?}");
        // Cosine distance: 1 - 0.6 and 1 - (-1).
        assert!((by_id[&near] - 0.4).abs() < 1e-3, "{by_id:?}");
        assert!((by_id[&far] - 2.0).abs() < 1e-3, "{by_id:?}");

        let missing = adapter
            .score_by_ids("Nope", "text", &[near], &[1.0, 0.0])
            .await
            .unwrap()
            .unwrap();
        assert!(missing.is_empty());
    }

    /// A table can hold two rows for one id (appended outside the folding
    /// upsert): both methods answer the id once, at its nearest row, and the
    /// repeat costs no other id its place (Python's
    /// `test_lancedb_answers_a_repeated_id_with_its_nearest_row_in_both_methods`).
    #[tokio::test]
    async fn score_by_ids_answers_a_repeated_id_with_its_nearest_row_in_both_methods() {
        let (adapter, _dir) = fresh_adapter().await;
        adapter.create_collection("Chunk", "text", 2).await.unwrap();
        let repeated = Uuid::new_v4();
        let other = Uuid::new_v4();
        // Nearest first for the query [1, 0]: repeated (0.0), its second row
        // (1.0), other (1.6) — a two-id limit would keep `repeated` twice.
        let table = adapter
            .store()
            .unwrap()
            .connection
            .open_table("Chunk_text")
            .execute()
            .await
            .unwrap();
        write_points(
            &table,
            build_schema(2),
            2,
            &[
                point(repeated, vec![0.0, 1.0], "far"),
                point(repeated, vec![1.0, 0.0], "near"),
                point(other, vec![-0.6, -0.8], "other"),
            ],
            &HashMap::new(),
            10,
        )
        .await
        .unwrap();

        let query = vec![1.0, 0.0];
        let single = adapter
            .score_by_ids("Chunk", "text", &[repeated, other], &query)
            .await
            .unwrap()
            .unwrap();
        let batch = adapter
            .score_by_ids_batch(
                "Chunk",
                "text",
                &[repeated, other],
                std::slice::from_ref(&query),
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(batch.len(), 1);
        for results in [&single, &batch[0]] {
            assert_eq!(results.len(), 2, "{results:?}");
            let by_id: HashMap<Uuid, &SearchResult> = results.iter().map(|r| (r.id, r)).collect();
            assert!(by_id[&repeated].distance.abs() < 1e-3, "{results:?}");
            assert_eq!(
                by_id[&repeated].metadata.get("kind").unwrap(),
                &json!("near")
            );
            assert!((by_id[&other].distance - 1.6).abs() < 1e-3, "{results:?}");
        }
    }

    /// The local scoring of `score_by_ids_batch` drops what LanceDB's exact
    /// search drops: a zero-norm row (its distance is `NaN`) for every query,
    /// and every row for a zero-norm query, exactly as `score_by_ids` does.
    #[tokio::test]
    async fn score_by_ids_batch_drops_nan_rows_like_score_by_ids() {
        let (adapter, _dir) = fresh_adapter().await;
        adapter.create_collection("Chunk", "text", 2).await.unwrap();
        let real = Uuid::new_v4();
        let zero = Uuid::new_v4();
        adapter
            .index_points(
                "Chunk",
                "text",
                &[
                    point(real, vec![0.6, 0.8], "a"),
                    point(zero, vec![0.0, 0.0], "b"),
                ],
            )
            .await
            .unwrap();

        let queries = vec![vec![1.0, 0.0], vec![0.0, 0.0]];
        let batch = adapter
            .score_by_ids_batch("Chunk", "text", &[real, zero], &queries)
            .await
            .unwrap()
            .unwrap();
        for (list, query) in batch.iter().zip(&queries) {
            let single = adapter
                .score_by_ids("Chunk", "text", &[real, zero], query)
                .await
                .unwrap()
                .unwrap();
            let ids = |results: &[SearchResult]| results.iter().map(|r| r.id).collect::<Vec<_>>();
            assert_eq!(ids(list), ids(&single), "query {query:?}");
            for (b, s) in list.iter().zip(&single) {
                assert!((b.distance - s.distance).abs() < 1e-6, "{b:?} vs {s:?}");
            }
        }
        assert_eq!(batch[0].len(), 1, "the zero-norm row is dropped");
        assert_eq!(batch[0][0].id, real);
        assert!(batch[1].is_empty(), "a zero-norm query scores nothing");
    }

    #[tokio::test]
    async fn retrieve_missing_collection_returns_empty() {
        let (adapter, _dir) = fresh_adapter().await;
        // Table was never created → TableNotFound must map to Ok([]).
        let results = adapter
            .retrieve("Nope", "text", &[Uuid::new_v4()])
            .await
            .unwrap();
        assert!(results.is_empty());
    }

    #[tokio::test]
    async fn retrieve_empty_ids_returns_empty() {
        let (adapter, _dir) = fresh_adapter().await;
        adapter.create_collection("Chunk", "text", 2).await.unwrap();
        let results = adapter.retrieve("Chunk", "text", &[]).await.unwrap();
        assert!(results.is_empty());
    }

    #[tokio::test]
    async fn upsert_raw_vectors_creates_and_full_replaces() {
        let (adapter, _dir) = fresh_adapter().await;
        let id1 = Uuid::new_v4();
        let id2 = Uuid::new_v4();

        // No prior create_collection — the raw upsert self-creates the table.
        let points = vec![
            point(id1, vec![1.0, 0.0], "a"),
            point(id2, vec![0.0, 1.0], "b"),
        ];
        adapter
            .upsert_raw_vectors("TruthCentroid", "vector", &points)
            .await
            .unwrap();
        assert!(
            adapter
                .has_collection("TruthCentroid", "vector")
                .await
                .unwrap()
        );
        assert_eq!(
            adapter
                .collection_size("TruthCentroid", "vector")
                .await
                .unwrap(),
            2
        );

        // Full-metadata replace of id1: the "kind" value flips, no second row.
        adapter
            .upsert_raw_vectors(
                "TruthCentroid",
                "vector",
                &[point(id1, vec![0.5, 0.5], "z")],
            )
            .await
            .unwrap();
        assert_eq!(
            adapter
                .collection_size("TruthCentroid", "vector")
                .await
                .unwrap(),
            2
        );
        let got = adapter
            .retrieve("TruthCentroid", "vector", &[id1])
            .await
            .unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].metadata.get("kind").unwrap(), &json!("z"));

        // Empty upsert is a no-op.
        adapter
            .upsert_raw_vectors("Other", "vector", &[])
            .await
            .unwrap();
        assert!(!adapter.has_collection("Other", "vector").await.unwrap());
    }

    #[tokio::test]
    async fn store_persists_across_reopen() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("persist.lance");
        let id = Uuid::new_v4();

        {
            let adapter = LanceDbAdapter::new(path.clone()).await.unwrap();
            adapter.create_collection("Chunk", "text", 2).await.unwrap();
            adapter
                .index_points("Chunk", "text", &[point(id, vec![1.0, 0.0], "v1")])
                .await
                .unwrap();
        }

        // Re-open at the same path; the table and row should still be there.
        let adapter = LanceDbAdapter::new(path).await.unwrap();
        assert!(adapter.has_collection("Chunk", "text").await.unwrap());
        let results = adapter
            .search_similar("Chunk", "text", &[1.0, 0.0], 1)
            .await
            .unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].id, id);
    }

    /// An operation still holds the store when the adapter is closed (as
    /// [`LanceDbAdapter::store`] hands it out): a reopen of the directory
    /// waits until that operation lets go, neither failing with STORE_IN_USE
    /// (close() stopped marking the claim releasing) nor opening next to it
    /// (close() let the claim go while the operation still held the store).
    /// A live (not closed) adapter's directory is refused at once.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_reopen_waits_for_an_operation_the_closed_adapter_still_runs() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let dir = tempdir().unwrap();
        let path = dir.path().join("store.lance");
        let first = LanceDbAdapter::new(path.clone()).await.unwrap();

        let started = std::time::Instant::now();
        let Err(VectorDBError::StoreInUse(_)) = LanceDbAdapter::new(path.clone()).await else {
            panic!("a second live open must be refused");
        };
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "a live adapter is refused at once, not waited for"
        );

        let in_flight = first.store().unwrap();
        first.close().await.unwrap();
        let released = Arc::new(AtomicBool::new(false));
        let operation = {
            let released = Arc::clone(&released);
            std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(300));
                released.store(true, Ordering::SeqCst);
                drop(in_flight);
            })
        };
        let second = LanceDbAdapter::new(path)
            .await
            .expect("the reopen waits for the in-flight operation to let go");
        assert!(
            released.load(Ordering::SeqCst),
            "the reopen got the directory while the closed adapter's operation still held it"
        );
        operation.join().unwrap();
        second.close().await.unwrap();
    }

    /// A `file://` URI is the local directory it names: claimed like the
    /// path (so the path and the URI are one store), opened there. (Unix:
    /// the test spells the URI from a Unix path.)
    #[cfg(unix)]
    #[tokio::test]
    async fn a_file_uri_is_claimed_as_the_directory_it_names() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("store.lance");
        let uri = format!("file://{}", path.display());
        let first = LanceDbAdapter::new(uri.clone().into()).await.unwrap();
        assert_eq!(
            first.store_paths(),
            vec![cognee_utils::store_claim::store_key(&path)]
        );
        let Err(VectorDBError::StoreInUse(_)) = LanceDbAdapter::new(path.clone()).await else {
            panic!("the plain path of an open file:// store must be refused");
        };
        first.create_collection("Chunk", "text", 2).await.unwrap();
        first.close().await.unwrap();
        drop(first);
        assert!(path.is_dir(), "the store lives at the path the URI names");
        let second = LanceDbAdapter::new(path).await.unwrap();
        assert!(second.has_collection("Chunk", "text").await.unwrap());
    }

    fn membership(row: &SearchResult) -> Vec<String> {
        row.metadata
            .get(crate::models::DATASET_IDS_KEY)
            .and_then(|v| v.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default()
    }

    #[test]
    fn write_batches_hold_about_sixteen_mib_of_vectors() {
        assert_eq!(write_batch_rows(1536), 2730);
        assert_eq!(write_batch_rows(4), 1024 * 1024);
        // A dimension too large for one row per budget still writes a row.
        assert_eq!(write_batch_rows(usize::MAX / 8), 1);
    }

    /// The SDK-507 write path: one `index_points` call split across several
    /// lance commits must land every row once and still union the membership
    /// of the rows it replaces — including ones whose batch is not the first.
    #[tokio::test]
    async fn a_write_split_across_batches_lands_every_row_and_unions_membership() {
        let (adapter, _dir) = fresh_adapter().await;
        adapter.create_collection("Chunk", "text", 2).await.unwrap();

        let ids: Vec<Uuid> = (0..5).map(|_| Uuid::new_v4()).collect();
        let tagged = |id: Uuid, ds: &str| {
            point(id, vec![1.0, 0.0], "v").with_metadata("dataset_id", json!(ds))
        };
        // Pre-existing rows for the first id (batch 1) and the last (batch 3).
        adapter
            .index_points(
                "Chunk",
                "text",
                &[tagged(ids[0], "ds-a"), tagged(ids[4], "ds-a")],
            )
            .await
            .unwrap();

        let incoming: Vec<VectorPoint> = ids.iter().map(|id| tagged(*id, "ds-b")).collect();
        adapter
            .upsert_indexed_points("Chunk", "text", &incoming, Some(2))
            .await
            .unwrap();

        assert_eq!(adapter.collection_size("Chunk", "text").await.unwrap(), 5);
        let rows = adapter.retrieve("Chunk", "text", &ids).await.unwrap();
        assert_eq!(rows.len(), 5);
        for row in &rows {
            assert_eq!(row.metadata["dataset_id"], json!("ds-b"), "row {}", row.id);
            // A row with nothing to replace is written verbatim, so only the
            // replaced ones carry the unioned membership array.
            let expected: Vec<&str> = if row.id == ids[0] || row.id == ids[4] {
                vec!["ds-a", "ds-b"]
            } else {
                vec![]
            };
            assert_eq!(membership(row), expected, "row {}", row.id);
        }
    }

    /// Validation covers the whole input before the delete: with the write
    /// split into batches, a bad point checked only when its batch is built
    /// would leave the rows it was meant to replace already deleted.
    #[tokio::test]
    async fn a_dimension_mismatch_in_a_later_batch_leaves_existing_rows_intact() {
        let (adapter, _dir) = fresh_adapter().await;
        adapter.create_collection("Chunk", "text", 2).await.unwrap();
        let id = Uuid::new_v4();
        adapter
            .index_points("Chunk", "text", &[point(id, vec![1.0, 0.0], "old")])
            .await
            .unwrap();

        let incoming = vec![
            point(id, vec![0.0, 1.0], "new"),
            point(Uuid::new_v4(), vec![1.0, 0.0], "ok"),
            point(Uuid::new_v4(), vec![1.0, 0.0, 0.0], "bad"),
        ];
        let err = adapter
            .upsert_indexed_points("Chunk", "text", &incoming, Some(1))
            .await
            .unwrap_err();
        assert!(
            matches!(err, VectorDBError::DimensionMismatch { .. }),
            "{err:?}"
        );

        assert_eq!(adapter.collection_size("Chunk", "text").await.unwrap(), 1);
        let rows = adapter.retrieve("Chunk", "text", &[id]).await.unwrap();
        assert_eq!(rows[0].metadata["kind"], json!("old"));
    }

    // -- VECTOR_COLLECTION_DIMENSIONS (port of Python's
    // test_lancedb_collection_vector_length.py) ------------------------------

    const MODEL_LENGTH: usize = 16;
    const SHORT: usize = 8;

    /// A deterministic vector of `MODEL_LENGTH` numbers for `text`.
    fn model_vector(text: &str) -> Vec<f32> {
        crate::collection_vector_length::test_model_vector(text, MODEL_LENGTH)
    }

    fn person(name: &str) -> VectorPoint {
        VectorPoint::new(Uuid::new_v4(), model_vector(name)).with_metadata("name", json!(name))
    }

    fn short_person_name() -> CollectionDimensions {
        CollectionDimensions::from_lengths([("_Person_name", SHORT)]).unwrap()
    }

    /// The width of the table's `vector` column, read from its schema.
    async fn width(adapter: &LanceDbAdapter, table_name: &str) -> usize {
        let table = adapter
            .store()
            .unwrap()
            .connection
            .open_table(table_name)
            .execute()
            .await
            .unwrap();
        dimension_from_schema(&table.schema().await.unwrap()).unwrap()
    }

    /// The vector stored for `id`.
    async fn stored_vector(adapter: &LanceDbAdapter, table_name: &str, id: Uuid) -> Vec<f32> {
        let table = adapter
            .store()
            .unwrap()
            .connection
            .open_table(table_name)
            .execute()
            .await
            .unwrap();
        let batches: Vec<RecordBatch> = table
            .query()
            .only_if(id_predicate([&id]))
            .execute()
            .await
            .unwrap()
            .try_collect()
            .await
            .unwrap();
        let mut rows = stored_rows_from_batches(batches).unwrap();
        assert_eq!(rows.len(), 1);
        rows.remove(0).vector
    }

    fn assert_close_to_zero(distance: f32) {
        assert!(distance.abs() < 1e-3, "{distance}");
    }

    #[tokio::test]
    async fn a_collection_set_shorter_stores_and_searches_cut_vectors() {
        let (adapter, _dir) = fresh_adapter().await;
        let adapter = adapter.with_collection_dimensions(short_person_name());
        let people: Vec<VectorPoint> = ["Ada", "Grace", "Hedy"].map(person).into();
        adapter
            .create_collection("_Person", "name", MODEL_LENGTH)
            .await
            .unwrap();
        adapter
            .index_points("_Person", "name", &people)
            .await
            .unwrap();
        adapter
            .create_collection("_Other", "name", MODEL_LENGTH)
            .await
            .unwrap();
        adapter
            .index_points("_Other", "name", &[person("Other")])
            .await
            .unwrap();

        assert_eq!(width(&adapter, "_Person_name").await, SHORT);
        assert_eq!(width(&adapter, "_Other_name").await, MODEL_LENGTH);

        // Stored cut: the first numbers, made unit length again.
        let stored = stored_vector(&adapter, "_Person_name", people[0].id).await;
        let expected = crate::shorten_vector(&people[0].vector, SHORT).unwrap();
        for (got, want) in stored.iter().zip(expected.iter()) {
            assert!((got - want).abs() < 2e-3, "{stored:?} vs {expected:?}");
        }
        let norm: f32 = stored.iter().map(|v| v * v).sum::<f32>().sqrt();
        assert!((norm - 1.0).abs() < 2e-3, "{norm}");

        // Every query path takes a query of the model's length.
        let hits = adapter
            .search_similar("_Person", "name", &model_vector("Ada"), 1)
            .await
            .unwrap();
        assert_eq!(hits[0].id, people[0].id);
        assert_close_to_zero(hits[0].distance);
        let batches = adapter
            .batch_search_similar(
                "_Person",
                "name",
                &[model_vector("Grace"), model_vector("Hedy")],
                1,
            )
            .await
            .unwrap();
        assert_eq!(
            batches.iter().map(|b| b[0].id).collect::<Vec<_>>(),
            [people[1].id, people[2].id]
        );
        let set = vec!["s".to_string()];
        adapter
            .search_similar_filtered("_Person", "name", &model_vector("Ada"), 1, Some(&set), "OR")
            .await
            .unwrap();
        let ids: Vec<Uuid> = people.iter().map(|p| p.id).collect();
        let scores = adapter
            .score_by_ids("_Person", "name", &ids, &model_vector("Hedy"))
            .await
            .unwrap()
            .unwrap();
        let nearest = scores
            .iter()
            .min_by(|a, b| a.distance.total_cmp(&b.distance))
            .unwrap();
        assert_eq!(nearest.id, people[2].id);
        let per_query = adapter
            .score_by_ids_batch("_Person", "name", &[people[1].id], &[model_vector("Grace")])
            .await
            .unwrap()
            .unwrap();
        assert_close_to_zero(per_query[0][0].distance);

        // A raw vector of the model's length is cut; one already of the
        // collection's length is taken as it is.
        let raw = VectorPoint::new(Uuid::new_v4(), model_vector("raw"));
        adapter
            .upsert_raw_vectors("_Person", "name", std::slice::from_ref(&raw))
            .await
            .unwrap();
        let scored = adapter
            .score_by_ids("_Person", "name", &[raw.id], &raw.vector)
            .await
            .unwrap()
            .unwrap();
        assert_close_to_zero(scored[0].distance);
        let cut = VectorPoint::new(
            Uuid::new_v4(),
            crate::shorten_vector(&model_vector("cut"), SHORT)
                .unwrap()
                .into_owned(),
        );
        adapter
            .upsert_raw_vectors("_Person", "name", std::slice::from_ref(&cut))
            .await
            .unwrap();
        let scored = adapter
            .score_by_ids("_Person", "name", &[cut.id], &model_vector("cut"))
            .await
            .unwrap()
            .unwrap();
        assert_close_to_zero(scored[0].distance);
        assert_eq!(adapter.collection_size("_Person", "name").await.unwrap(), 5);
    }

    #[tokio::test]
    async fn a_raw_upsert_creates_a_collection_the_setting_names_at_its_length() {
        let (adapter, _dir) = fresh_adapter().await;
        let adapter = adapter.with_collection_dimensions(short_person_name());
        adapter
            .upsert_raw_vectors("_Person", "name", &[person("Ada")])
            .await
            .unwrap();
        assert_eq!(width(&adapter, "_Person_name").await, SHORT);

        // A vector of neither length, or whose head cannot be made unit
        // length, is refused before anything is created.
        let err = adapter
            .upsert_raw_vectors(
                "_Person",
                "other",
                &[
                    person("Ada"),
                    VectorPoint::new(Uuid::new_v4(), vec![1.0; 3]),
                ],
            )
            .await
            .unwrap_err();
        // The batch disagrees with itself: Python's
        // `validate_raw_vector_points` text.
        assert_eq!(
            err.to_string(),
            format!("Storage error: Raw vector size 3 does not match expected size {MODEL_LENGTH}")
        );
        let mut zero_head = vec![0.0; MODEL_LENGTH];
        zero_head[MODEL_LENGTH - 1] = 1.0;
        let err = adapter
            .upsert_raw_vectors(
                "_Person",
                "name",
                &[VectorPoint::new(Uuid::new_v4(), zero_head)],
            )
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "Storage error: The first 8 numbers of a vector cannot be made unit length."
        );
        assert!(!adapter.has_collection("_Person", "other").await.unwrap());
        assert_eq!(adapter.collection_size("_Person", "name").await.unwrap(), 1);
    }

    /// A changed setting does not change a collection that already exists:
    /// it is refused until the collection is re-created, as
    /// `cognee::api::reembed_dataset` re-creates it.
    #[tokio::test]
    async fn a_collection_keeps_its_length_once_created() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("store.lance");
        let before = LanceDbAdapter::new(path.clone()).await.unwrap();
        let people: Vec<VectorPoint> = ["Ada", "Grace"].map(person).into();
        before
            .create_collection("_Person", "name", MODEL_LENGTH)
            .await
            .unwrap();
        before
            .index_points("_Person", "name", &people)
            .await
            .unwrap();

        // The setting now names the collection: a restart with it set (one
        // live adapter per directory, so the first goes first).
        drop(before);
        let after = LanceDbAdapter::new(path)
            .await
            .unwrap()
            .with_collection_dimensions(short_person_name());
        let refused = |result: VectorDBError, what: &str| {
            let mismatch = result
                .collection_length_mismatch()
                .unwrap_or_else(|| panic!("{what}: a length mismatch, got {result:?}"));
            assert_eq!(
                (
                    mismatch.collection.as_str(),
                    mismatch.stored,
                    mismatch.configured
                ),
                ("_Person_name", MODEL_LENGTH, SHORT),
                "{what}"
            );
        };
        refused(
            after
                .search_similar("_Person", "name", &model_vector("Ada"), 1)
                .await
                .unwrap_err(),
            "search_similar",
        );
        refused(
            after
                .index_points("_Person", "name", &[person("Hedy")])
                .await
                .unwrap_err(),
            "index_points",
        );
        refused(
            after
                .score_by_ids("_Person", "name", &[people[0].id], &model_vector("x"))
                .await
                .unwrap_err(),
            "score_by_ids",
        );
        refused(
            after
                .score_by_ids_batch("_Person", "name", &[people[0].id], &[model_vector("x")])
                .await
                .unwrap_err(),
            "score_by_ids_batch",
        );
        refused(
            after
                .upsert_raw_vectors("_Person", "name", &[person("Hedy")])
                .await
                .unwrap_err(),
            "upsert_raw_vectors",
        );
        assert_eq!(after.collection_size("_Person", "name").await.unwrap(), 2);
        assert_eq!(width(&after, "_Person_name").await, MODEL_LENGTH);
    }
}
