use std::collections::{BTreeMap, BTreeSet, HashSet};

use chrono::{DateTime, Utc};
use cognee_utils::tracing_keys::{COGNEE_DB_ROW_COUNT, COGNEE_DB_SYSTEM};
use sea_orm::sea_query::{Alias, Expr, OnConflict, Query, SimpleExpr};
use sea_orm::{
    ColumnTrait, Condition, ConnectionTrait, DatabaseConnection, DbBackend, EntityTrait, ExprTrait,
    PaginatorTrait, QueryFilter, QueryOrder, QuerySelect, TransactionTrait,
};
use tracing::{Span, instrument, warn};
use uuid::Uuid;

use crate::conversions::map_sea_err;
use crate::database_system_label;
use crate::entities::{edge, node};
use crate::types::{DatabaseError, GraphEdge, GraphNode};
use crate::uuid_hex;
use cognee_models::EdgeType;
use cognee_utils::id_generation::normalize_identifier;

/// Max rows per provenance INSERT. A multi-row `insert_many` binds
/// `rows × columns` parameters in one statement, and SQLite caps that at
/// `SQLITE_MAX_VARIABLE_NUMBER` (999 on very old builds, 32766 since 3.32).
/// The node/edge tables have ~10 columns, so 500 rows ≈ 5 000 bound values —
/// comfortably under SQLite's cap and Postgres' 65 535. Without batching, a
/// large graph (e.g. a full-length book) overflows the cap and the upsert
/// fails with "too many SQL variables".
const PROVENANCE_INSERT_BATCH: usize = 500;

/// Return references to `items` de-duplicated by `key`, keeping the **last**
/// occurrence of each key, in forward order.
///
/// Postgres rejects an `INSERT … ON CONFLICT (id) DO UPDATE` whose VALUES list
/// names the same conflict-target row more than once ("ON CONFLICT DO UPDATE
/// command cannot affect row a second time"). The provenance upserts can be
/// handed a batch that repeats a node/edge id (e.g. the same entity re-emitted
/// within one chunk); collapsing to the last occurrence keeps the upsert legal
/// while preserving update semantics — the last write wins, exactly as it would
/// if the duplicates landed in separate statements. SQLite tolerates the
/// duplicate, so this only matters on Postgres, but de-duplicating for both
/// keeps behaviour identical across backends.
fn dedup_keeping_last<T, F>(items: &[T], key: F) -> Vec<&T>
where
    F: Fn(&T) -> Uuid,
{
    // Walk backwards: the first time a key is seen is its last occurrence.
    let mut seen: HashSet<Uuid> = HashSet::with_capacity(items.len());
    let mut out: Vec<&T> = Vec::with_capacity(items.len());
    for item in items.iter().rev() {
        if seen.insert(key(item)) {
            out.push(item);
        }
    }
    out.reverse();
    out
}

/// Upsert node provenance rows on the given connection.
///
/// Delegates to the connection-generic impl; this concrete signature is the
/// published API (cognee-database is on crates.io, and generalizing the
/// parameter would break `&Arc<DatabaseConnection>` callers via lost deref
/// coercion). Transactional callers go through [`upsert_provenance_graph`].
///
/// The `err`-recording span lives here on the public entry point (and on
/// [`upsert_provenance_graph`]), not on the generic `_on` impl, so a single
/// failure records exactly one ERROR event whether the caller is a direct
/// upsert or the transactional provenance path.
#[instrument(
    name = "cognee.db.relational.graph_storage.upsert_nodes",
    level = "info",
    skip_all,
    fields(cognee.db.system = tracing::field::Empty),
    err,
)]
pub async fn upsert_nodes(
    db: &DatabaseConnection,
    nodes: &[GraphNode],
) -> Result<(), DatabaseError> {
    upsert_nodes_on(db, nodes).await
}

async fn upsert_nodes_on<C: ConnectionTrait>(
    db: &C,
    nodes: &[GraphNode],
) -> Result<(), DatabaseError> {
    Span::current().record(COGNEE_DB_SYSTEM, crate::connection_system_label(db));
    if nodes.is_empty() {
        return Ok(());
    }
    // Chunk so a single statement never exceeds the DB's bound-variable cap.
    for batch in nodes.chunks(PROVENANCE_INSERT_BATCH) {
        // Collapse duplicate ids within the batch (keep last) so Postgres' ON
        // CONFLICT DO UPDATE never touches the same row twice.
        let models: Vec<node::ActiveModel> = dedup_keeping_last(batch, |n| n.id)
            .into_iter()
            .map(node::ActiveModel::from)
            .collect();
        node::Entity::insert_many(models)
            .on_conflict(
                // `PipelineRunId` is deliberately absent from this list: the
                // row id is keyed by logical identity, not by run, so the row
                // records the run that *created* the artifact. Letting a later
                // run overwrite the tag would make that run's rollback delete
                // a node an earlier, successful run created. Python's
                // `upsert_nodes.py` switched to `on_conflict_do_nothing` for
                // the same reason.
                OnConflict::column(node::Column::Id)
                    .update_columns([
                        node::Column::Slug,
                        node::Column::UserId,
                        node::Column::DataId,
                        node::Column::DatasetId,
                        node::Column::Label,
                        node::Column::NodeType,
                        node::Column::IndexedFields,
                        node::Column::Attributes,
                    ])
                    .to_owned(),
            )
            .exec(db)
            .await
            .map_err(map_sea_err)?;
    }
    Ok(())
}

#[instrument(
    name = "cognee.db.relational.graph_storage.get_nodes_by_dataset",
    level = "info",
    skip_all,
    fields(
        cognee.db.system = tracing::field::Empty,
        cognee.db.row_count = tracing::field::Empty,
    ),
    err,
)]
pub async fn get_nodes_by_dataset(
    db: &DatabaseConnection,
    dataset_id: Uuid,
) -> Result<Vec<GraphNode>, DatabaseError> {
    Span::current().record(COGNEE_DB_SYSTEM, database_system_label(db));
    let rows: Vec<GraphNode> = node::Entity::find()
        .filter(node::Column::DatasetId.eq(uuid_hex::to_hex(dataset_id)))
        .order_by_asc(node::Column::CreatedAt)
        .all(db)
        .await
        .map_err(map_sea_err)?
        .into_iter()
        .map(GraphNode::from)
        .collect();
    Span::current().record(COGNEE_DB_ROW_COUNT, rows.len() as i64);
    Ok(rows)
}

/// Count the provenance node rows of a dataset, without loading them.
#[instrument(
    name = "cognee.db.relational.graph_storage.count_nodes_by_dataset",
    level = "info",
    skip_all,
    fields(
        cognee.db.system = tracing::field::Empty,
        cognee.db.row_count = tracing::field::Empty,
    ),
    err,
)]
pub async fn count_nodes_by_dataset(
    db: &DatabaseConnection,
    dataset_id: Uuid,
) -> Result<usize, DatabaseError> {
    Span::current().record(COGNEE_DB_SYSTEM, database_system_label(db));
    let count = node::Entity::find()
        .filter(node::Column::DatasetId.eq(uuid_hex::to_hex(dataset_id)))
        .count(db)
        .await
        .map_err(map_sea_err)?;
    Span::current().record(COGNEE_DB_ROW_COUNT, count as i64);
    Ok(count as usize)
}

#[instrument(
    name = "cognee.db.relational.graph_storage.delete_nodes_by_data",
    level = "info",
    skip_all,
    fields(cognee.db.system = tracing::field::Empty),
    err,
)]
pub async fn delete_nodes_by_data(
    db: &DatabaseConnection,
    data_id: Uuid,
) -> Result<(), DatabaseError> {
    Span::current().record(COGNEE_DB_SYSTEM, database_system_label(db));
    node::Entity::delete_many()
        .filter(node::Column::DataId.eq(uuid_hex::to_hex(data_id)))
        .exec(db)
        .await
        .map_err(map_sea_err)?;
    Ok(())
}

/// Upsert edge provenance rows on the given connection.
///
/// Delegates to the connection-generic impl; this concrete signature is the
/// published API (see [`upsert_nodes`]). Transactional callers go through
/// [`upsert_provenance_graph`]. The `err` span lives here, not on the generic
/// `_on` impl, so one failure records exactly one ERROR event (see
/// [`upsert_nodes`]).
#[instrument(
    name = "cognee.db.relational.graph_storage.upsert_edges",
    level = "info",
    skip_all,
    fields(cognee.db.system = tracing::field::Empty),
    err,
)]
pub async fn upsert_edges(
    db: &DatabaseConnection,
    edges: &[GraphEdge],
) -> Result<(), DatabaseError> {
    upsert_edges_on(db, edges).await
}

async fn upsert_edges_on<C: ConnectionTrait>(
    db: &C,
    edges: &[GraphEdge],
) -> Result<(), DatabaseError> {
    Span::current().record(COGNEE_DB_SYSTEM, crate::connection_system_label(db));
    if edges.is_empty() {
        return Ok(());
    }
    // Chunk so a single statement never exceeds the DB's bound-variable cap.
    for batch in edges.chunks(PROVENANCE_INSERT_BATCH) {
        // Collapse duplicate ids within the batch (keep last) so Postgres' ON
        // CONFLICT DO UPDATE never touches the same row twice.
        let models: Vec<edge::ActiveModel> = dedup_keeping_last(batch, |e| e.id)
            .into_iter()
            .map(edge::ActiveModel::from)
            .collect();
        edge::Entity::insert_many(models)
            .on_conflict(
                // `PipelineRunId` is deliberately absent — see `upsert_nodes_on`.
                OnConflict::column(edge::Column::Id)
                    .update_columns([
                        edge::Column::Slug,
                        edge::Column::UserId,
                        edge::Column::DataId,
                        edge::Column::DatasetId,
                        edge::Column::SourceNodeId,
                        edge::Column::DestinationNodeId,
                        edge::Column::RelationshipName,
                        edge::Column::Label,
                        edge::Column::Attributes,
                    ])
                    .to_owned(),
            )
            .exec(db)
            .await
            .map_err(map_sea_err)?;
    }
    Ok(())
}

/// Upsert a provenance node+edge group atomically in one transaction.
///
/// A failure partway through rolls the whole group back (the transaction is
/// dropped uncommitted, which sea-orm turns into a rollback), so the
/// provenance graph never ends up half-written.
///
/// `begin()` issues a deferred `BEGIN`, but this transaction is write-first:
/// the first statement is an upsert, which takes SQLite's write lock
/// immediately, so there is no read-to-write lock upgrade to deadlock on.
///
/// On SQLite this holds the single writer lock for the whole group (all node
/// batches, then all edge batches) — a deliberate trade for atomicity. Under
/// WAL, readers are never blocked; a concurrent writer on the same file waits
/// out the 120s `busy_timeout` (`SQLITE_BUSY_TIMEOUT`, see `connect_sqlite`)
/// rather than failing with `SQLITE_BUSY`, since the batches are pre-built
/// local inserts that commit well within that window.
#[instrument(
    name = "cognee.db.relational.graph_storage.upsert_provenance_graph",
    level = "info",
    skip_all,
    fields(cognee.db.system = tracing::field::Empty),
    err,
)]
pub async fn upsert_provenance_graph(
    db: &DatabaseConnection,
    nodes: &[GraphNode],
    edges: &[GraphEdge],
) -> Result<(), DatabaseError> {
    Span::current().record(COGNEE_DB_SYSTEM, database_system_label(db));
    if nodes.is_empty() && edges.is_empty() {
        return Ok(());
    }
    let txn = db.begin().await.map_err(map_sea_err)?;
    upsert_nodes_on(&txn, nodes).await?;
    upsert_edges_on(&txn, edges).await?;
    txn.commit().await.map_err(map_sea_err)?;
    Ok(())
}

#[instrument(
    name = "cognee.db.relational.graph_storage.get_edges_by_dataset",
    level = "info",
    skip_all,
    fields(
        cognee.db.system = tracing::field::Empty,
        cognee.db.row_count = tracing::field::Empty,
    ),
    err,
)]
pub async fn get_edges_by_dataset(
    db: &DatabaseConnection,
    dataset_id: Uuid,
) -> Result<Vec<GraphEdge>, DatabaseError> {
    Span::current().record(COGNEE_DB_SYSTEM, database_system_label(db));
    let rows: Vec<GraphEdge> = edge::Entity::find()
        .filter(edge::Column::DatasetId.eq(uuid_hex::to_hex(dataset_id)))
        .order_by_asc(edge::Column::CreatedAt)
        .all(db)
        .await
        .map_err(map_sea_err)?
        .into_iter()
        .map(GraphEdge::from)
        .collect();
    Span::current().record(COGNEE_DB_ROW_COUNT, rows.len() as i64);
    Ok(rows)
}

/// Return edges for `dataset_id` created strictly after `since`, ordered by
/// `created_at` ascending and limited to `limit` rows. Used by Stage 4 of
/// `improve()` for incremental graph→session synchronisation.
///
/// When `since` is `None`, returns the oldest `limit` edges in the dataset.
#[instrument(
    name = "cognee.db.relational.graph_storage.get_edges_since",
    level = "info",
    skip_all,
    fields(
        cognee.db.system = tracing::field::Empty,
        cognee.db.row_count = tracing::field::Empty,
    ),
    err,
)]
pub async fn get_edges_since(
    db: &DatabaseConnection,
    dataset_id: Uuid,
    since: Option<DateTime<Utc>>,
    limit: u64,
) -> Result<Vec<GraphEdge>, DatabaseError> {
    Span::current().record(COGNEE_DB_SYSTEM, database_system_label(db));
    let mut q = edge::Entity::find()
        .filter(edge::Column::DatasetId.eq(uuid_hex::to_hex(dataset_id)))
        .order_by_asc(edge::Column::CreatedAt)
        .limit(limit);
    if let Some(ts) = since {
        q = q.filter(edge::Column::CreatedAt.gt(ts));
    }
    let rows: Vec<GraphEdge> = q
        .all(db)
        .await
        .map_err(map_sea_err)?
        .into_iter()
        .map(GraphEdge::from)
        .collect();
    Span::current().record(COGNEE_DB_ROW_COUNT, rows.len() as i64);
    Ok(rows)
}

/// Batch-fetch nodes by their string IDs (hex form). Used by Stage 4 to
/// resolve edge endpoints to full node metadata for JSON-line rendering.
#[instrument(
    name = "cognee.db.relational.graph_storage.get_nodes_by_ids",
    level = "info",
    skip_all,
    fields(
        cognee.db.system = tracing::field::Empty,
        cognee.db.row_count = tracing::field::Empty,
    ),
    err,
)]
pub async fn get_nodes_by_ids(
    db: &DatabaseConnection,
    ids: &[String],
) -> Result<Vec<GraphNode>, DatabaseError> {
    Span::current().record(COGNEE_DB_SYSTEM, database_system_label(db));
    if ids.is_empty() {
        Span::current().record(COGNEE_DB_ROW_COUNT, 0i64);
        return Ok(Vec::new());
    }
    let rows: Vec<GraphNode> = node::Entity::find()
        .filter(node::Column::Id.is_in(ids.to_vec()))
        .all(db)
        .await
        .map_err(map_sea_err)?
        .into_iter()
        .map(GraphNode::from)
        .collect();
    Span::current().record(COGNEE_DB_ROW_COUNT, rows.len() as i64);
    Ok(rows)
}

#[instrument(
    name = "cognee.db.relational.graph_storage.delete_edges_by_data",
    level = "info",
    skip_all,
    fields(cognee.db.system = tracing::field::Empty),
    err,
)]
pub async fn delete_edges_by_data(
    db: &DatabaseConnection,
    data_id: Uuid,
) -> Result<(), DatabaseError> {
    Span::current().record(COGNEE_DB_SYSTEM, database_system_label(db));
    edge::Entity::delete_many()
        .filter(edge::Column::DataId.eq(uuid_hex::to_hex(data_id)))
        .exec(db)
        .await
        .map_err(map_sea_err)?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Queries scoped by (data_id, dataset_id)
// ---------------------------------------------------------------------------

/// Get all provenance nodes for a specific `(data_id, dataset_id)` pair.
#[instrument(
    name = "cognee.db.relational.graph_storage.get_nodes_by_data",
    level = "info",
    skip_all,
    fields(
        cognee.db.system = tracing::field::Empty,
        cognee.db.row_count = tracing::field::Empty,
    ),
    err,
)]
pub async fn get_nodes_by_data(
    db: &DatabaseConnection,
    data_id: Uuid,
    dataset_id: Uuid,
) -> Result<Vec<GraphNode>, DatabaseError> {
    Span::current().record(COGNEE_DB_SYSTEM, database_system_label(db));
    let rows: Vec<GraphNode> = node::Entity::find()
        .filter(
            Condition::all()
                .add(node::Column::DataId.eq(uuid_hex::to_hex(data_id)))
                .add(node::Column::DatasetId.eq(uuid_hex::to_hex(dataset_id))),
        )
        .order_by_asc(node::Column::CreatedAt)
        .all(db)
        .await
        .map_err(map_sea_err)?
        .into_iter()
        .map(GraphNode::from)
        .collect();
    Span::current().record(COGNEE_DB_ROW_COUNT, rows.len() as i64);
    Ok(rows)
}

/// Get all provenance edges for a specific `(data_id, dataset_id)` pair.
#[instrument(
    name = "cognee.db.relational.graph_storage.get_edges_by_data",
    level = "info",
    skip_all,
    fields(
        cognee.db.system = tracing::field::Empty,
        cognee.db.row_count = tracing::field::Empty,
    ),
    err,
)]
pub async fn get_edges_by_data(
    db: &DatabaseConnection,
    data_id: Uuid,
    dataset_id: Uuid,
) -> Result<Vec<GraphEdge>, DatabaseError> {
    Span::current().record(COGNEE_DB_SYSTEM, database_system_label(db));
    let rows: Vec<GraphEdge> = edge::Entity::find()
        .filter(
            Condition::all()
                .add(edge::Column::DataId.eq(uuid_hex::to_hex(data_id)))
                .add(edge::Column::DatasetId.eq(uuid_hex::to_hex(dataset_id))),
        )
        .order_by_asc(edge::Column::CreatedAt)
        .all(db)
        .await
        .map_err(map_sea_err)?
        .into_iter()
        .map(GraphEdge::from)
        .collect();
    Span::current().record(COGNEE_DB_ROW_COUNT, rows.len() as i64);
    Ok(rows)
}

// ---------------------------------------------------------------------------
// Dataset-scoped deletion of provenance rows
// ---------------------------------------------------------------------------

/// Delete all provenance node rows for a given dataset.
#[instrument(
    name = "cognee.db.relational.graph_storage.delete_nodes_by_dataset",
    level = "info",
    skip_all,
    fields(cognee.db.system = tracing::field::Empty),
    err,
)]
pub async fn delete_nodes_by_dataset(
    db: &DatabaseConnection,
    dataset_id: Uuid,
) -> Result<(), DatabaseError> {
    Span::current().record(COGNEE_DB_SYSTEM, database_system_label(db));
    node::Entity::delete_many()
        .filter(node::Column::DatasetId.eq(uuid_hex::to_hex(dataset_id)))
        .exec(db)
        .await
        .map_err(map_sea_err)?;
    Ok(())
}

/// Delete all provenance edge rows for a given dataset.
#[instrument(
    name = "cognee.db.relational.graph_storage.delete_edges_by_dataset",
    level = "info",
    skip_all,
    fields(cognee.db.system = tracing::field::Empty),
    err,
)]
pub async fn delete_edges_by_dataset(
    db: &DatabaseConnection,
    dataset_id: Uuid,
) -> Result<(), DatabaseError> {
    Span::current().record(COGNEE_DB_SYSTEM, database_system_label(db));
    edge::Entity::delete_many()
        .filter(edge::Column::DatasetId.eq(uuid_hex::to_hex(dataset_id)))
        .exec(db)
        .await
        .map_err(map_sea_err)?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Data-scoped deletion of provenance rows
// ---------------------------------------------------------------------------

/// Delete provenance node rows for a specific `(data_id, dataset_id)` pair.
#[instrument(
    name = "cognee.db.relational.graph_storage.delete_nodes_for_data",
    level = "info",
    skip_all,
    fields(cognee.db.system = tracing::field::Empty),
    err,
)]
pub async fn delete_nodes_for_data(
    db: &DatabaseConnection,
    data_id: Uuid,
    dataset_id: Uuid,
) -> Result<(), DatabaseError> {
    Span::current().record(COGNEE_DB_SYSTEM, database_system_label(db));
    node::Entity::delete_many()
        .filter(
            Condition::all()
                .add(node::Column::DataId.eq(uuid_hex::to_hex(data_id)))
                .add(node::Column::DatasetId.eq(uuid_hex::to_hex(dataset_id))),
        )
        .exec(db)
        .await
        .map_err(map_sea_err)?;
    Ok(())
}

/// Delete provenance edge rows for a specific `(data_id, dataset_id)` pair.
#[instrument(
    name = "cognee.db.relational.graph_storage.delete_edges_for_data",
    level = "info",
    skip_all,
    fields(cognee.db.system = tracing::field::Empty),
    err,
)]
pub async fn delete_edges_for_data(
    db: &DatabaseConnection,
    data_id: Uuid,
    dataset_id: Uuid,
) -> Result<(), DatabaseError> {
    Span::current().record(COGNEE_DB_SYSTEM, database_system_label(db));
    edge::Entity::delete_many()
        .filter(
            Condition::all()
                .add(edge::Column::DataId.eq(uuid_hex::to_hex(data_id)))
                .add(edge::Column::DatasetId.eq(uuid_hex::to_hex(dataset_id))),
        )
        .exec(db)
        .await
        .map_err(map_sea_err)?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Count queries scoped by (data_id, dataset_id)
// ---------------------------------------------------------------------------

/// Count provenance node rows for a specific `(data_id, dataset_id)` pair.
#[instrument(
    name = "cognee.db.relational.graph_storage.count_nodes_for_data",
    level = "info",
    skip_all,
    fields(
        cognee.db.system = tracing::field::Empty,
        cognee.db.row_count = tracing::field::Empty,
    ),
    err,
)]
pub async fn count_nodes_for_data(
    db: &DatabaseConnection,
    data_id: Uuid,
    dataset_id: Uuid,
) -> Result<usize, DatabaseError> {
    Span::current().record(COGNEE_DB_SYSTEM, database_system_label(db));
    let count = node::Entity::find()
        .filter(
            Condition::all()
                .add(node::Column::DataId.eq(uuid_hex::to_hex(data_id)))
                .add(node::Column::DatasetId.eq(uuid_hex::to_hex(dataset_id))),
        )
        .count(db)
        .await
        .map_err(map_sea_err)?;
    Span::current().record(COGNEE_DB_ROW_COUNT, count as i64);
    Ok(count as usize)
}

/// Count provenance edge rows for a specific `(data_id, dataset_id)` pair.
#[instrument(
    name = "cognee.db.relational.graph_storage.count_edges_for_data",
    level = "info",
    skip_all,
    fields(
        cognee.db.system = tracing::field::Empty,
        cognee.db.row_count = tracing::field::Empty,
    ),
    err,
)]
pub async fn count_edges_for_data(
    db: &DatabaseConnection,
    data_id: Uuid,
    dataset_id: Uuid,
) -> Result<usize, DatabaseError> {
    Span::current().record(COGNEE_DB_SYSTEM, database_system_label(db));
    let count = edge::Entity::find()
        .filter(
            Condition::all()
                .add(edge::Column::DataId.eq(uuid_hex::to_hex(data_id)))
                .add(edge::Column::DatasetId.eq(uuid_hex::to_hex(dataset_id))),
        )
        .count(db)
        .await
        .map_err(map_sea_err)?;
    Span::current().record(COGNEE_DB_ROW_COUNT, count as i64);
    Ok(count as usize)
}

// ---------------------------------------------------------------------------
// Unique (non-shared) node/edge queries for safe single-data deletion
// ---------------------------------------------------------------------------

/// Which other provenance rows protect an artifact from a data-scoped delete.
///
/// Entity ids are content-addressed and carry no dataset, so two datasets that
/// name the same entity write ownership rows for the same `slug`. Whether the
/// other dataset's rows protect the artifact depends on whether the two
/// datasets share one physical graph and vector store. Python makes the same
/// choice on `backend_access_control_enabled()`
/// (`delete_data_nodes_and_edges.py`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClaimantScope {
    /// Only rows of another data item in the *same* dataset protect an
    /// artifact: Python's `get_data_related_nodes`. Right under per-dataset
    /// storage, where each dataset has its own graph and vector databases and
    /// the same `slug` in another dataset names a different physical artifact.
    SameDataset,
    /// A row of any other `(dataset_id, data_id)` pair protects it: Python's
    /// `get_global_data_related_nodes`. Right for one shared store (the
    /// default), where deleting a node another dataset's row still names would
    /// corrupt that dataset (SDK-948).
    AnyDataset,
}

/// The rows of table alias `row` (`nodes` or `edges`) that belong to some
/// owner other than `(data_hex, dataset_hex)` and, under `scope`, count as
/// claimants. Both tables name their owner columns `dataset_id` and `data_id`.
fn claimed_elsewhere(
    row: &Alias,
    scope: ClaimantScope,
    data_hex: &str,
    dataset_hex: &str,
) -> Condition {
    let dataset = || Expr::col((row.clone(), Alias::new("dataset_id")));
    let data = || Expr::col((row.clone(), Alias::new("data_id")));
    match scope {
        ClaimantScope::SameDataset => Condition::all()
            .add(dataset().eq(dataset_hex))
            .add(data().ne(data_hex)),
        ClaimantScope::AnyDataset => Condition::any()
            .add(dataset().ne(dataset_hex))
            .add(data().ne(data_hex)),
    }
}

/// Return nodes belonging to `(data_id, dataset_id)` whose slug no other
/// owner claims, with "other owner" as `scope` defines it.
///
/// Python's `get_data_related_nodes` (`SameDataset`) and
/// `get_global_data_related_nodes(data_id, dataset_id=…)` (`AnyDataset`).
#[instrument(
    name = "cognee.db.relational.graph_storage.get_unique_nodes_for_data",
    level = "info",
    skip_all,
    fields(
        cognee.db.system = tracing::field::Empty,
        cognee.db.row_count = tracing::field::Empty,
    ),
    err,
)]
pub async fn get_unique_nodes_for_data(
    db: &DatabaseConnection,
    data_id: Uuid,
    dataset_id: Uuid,
    scope: ClaimantScope,
) -> Result<Vec<GraphNode>, DatabaseError> {
    Span::current().record(COGNEE_DB_SYSTEM, database_system_label(db));
    let data_hex = uuid_hex::to_hex(data_id);
    let dataset_hex = uuid_hex::to_hex(dataset_id);

    // One correlated NOT EXISTS: the item's rows whose slug no claimant row
    // also names.
    let n2 = Alias::new("n2");
    let shared = Query::select()
        .expr(Expr::val(1))
        .from_as(Alias::new("nodes"), n2.clone())
        .cond_where(
            Condition::all()
                .add(
                    Expr::col((n2.clone(), node::Column::Slug))
                        .equals((Alias::new("nodes"), node::Column::Slug)),
                )
                .add(claimed_elsewhere(&n2, scope, &data_hex, &dataset_hex)),
        )
        .to_owned();

    let rows: Vec<GraphNode> = node::Entity::find()
        .filter(node::Column::DataId.eq(&data_hex))
        .filter(node::Column::DatasetId.eq(&dataset_hex))
        .filter(Expr::exists(shared).not())
        .all(db)
        .await
        .map_err(map_sea_err)?
        .into_iter()
        .map(GraphNode::from)
        .collect();
    Span::current().record(COGNEE_DB_ROW_COUNT, rows.len() as i64);
    Ok(rows)
}

/// Return edges belonging to `(data_id, dataset_id)` that no other owner
/// claims; see [`get_unique_nodes_for_data`].
///
/// An edge is identified by its `(source, target, relationship)` triple
/// ([`Ledger::Edges`]), not by its slug (SDK-1694 O6). A structural row's slug
/// is Python's `generate_edge_id` of its text alone, so every `is_a` row, and
/// every `is_part_of` row, shares one slug: under slug identity a document's
/// own `is_a` edge was never its own while any other document had one.
/// Fresh Python decides the same way: its default delete is the
/// graph-provenance one (`provenance_delete_planner`), which keeps source refs
/// per edge triple and deletes an edge when its last ref goes. Only Python's
/// legacy ledger path (`get_data_related_edges`) compares slugs, over a
/// ledger that keeps one row per edge, its first writer's. For a semantic row
/// the two identities agree: its slug is `triplet_slug` of the same three
/// values.
#[instrument(
    name = "cognee.db.relational.graph_storage.get_unique_edges_for_data",
    level = "info",
    skip_all,
    fields(
        cognee.db.system = tracing::field::Empty,
        cognee.db.row_count = tracing::field::Empty,
    ),
    err,
)]
pub async fn get_unique_edges_for_data(
    db: &DatabaseConnection,
    data_id: Uuid,
    dataset_id: Uuid,
    scope: ClaimantScope,
) -> Result<Vec<GraphEdge>, DatabaseError> {
    Span::current().record(COGNEE_DB_SYSTEM, database_system_label(db));
    let data_hex = uuid_hex::to_hex(data_id);
    let dataset_hex = uuid_hex::to_hex(dataset_id);

    let e2 = Alias::new("e2");
    let shared = Query::select()
        .expr(Expr::val(1))
        .from_as(Alias::new("edges"), e2.clone())
        .cond_where(
            same_artifact(Ledger::Edges, "e2", "edges").add(claimed_elsewhere(
                &e2,
                scope,
                &data_hex,
                &dataset_hex,
            )),
        )
        .to_owned();

    let rows: Vec<GraphEdge> = edge::Entity::find()
        .filter(edge::Column::DataId.eq(&data_hex))
        .filter(edge::Column::DatasetId.eq(&dataset_hex))
        .filter(Expr::exists(shared).not())
        .all(db)
        .await
        .map_err(map_sea_err)?
        .into_iter()
        .map(GraphEdge::from)
        .collect();
    Span::current().record(COGNEE_DB_ROW_COUNT, rows.len() as i64);
    Ok(rows)
}

/// Return the node rows of `dataset_ids` whose slug no row of any *other*
/// dataset claims: the graph nodes and vector points a delete of those
/// datasets may remove from a shared store.
///
/// Python's `get_global_dataset_related_nodes` for one dataset. Taking a set
/// lets a preview of several datasets count a slug that only they share once,
/// as the run (one dataset after another, each removing its ledger rows)
/// deletes it once: with the last of them. Not for per-dataset storage, where
/// a dataset's own databases are dropped whole. An empty set selects nothing.
#[instrument(
    name = "cognee.db.relational.graph_storage.get_unique_nodes_for_datasets",
    level = "info",
    skip_all,
    fields(
        cognee.db.system = tracing::field::Empty,
        cognee.db.row_count = tracing::field::Empty,
    ),
    err,
)]
pub async fn get_unique_nodes_for_datasets(
    db: &DatabaseConnection,
    dataset_ids: &[Uuid],
) -> Result<Vec<GraphNode>, DatabaseError> {
    Span::current().record(COGNEE_DB_SYSTEM, database_system_label(db));
    if dataset_ids.is_empty() {
        Span::current().record(COGNEE_DB_ROW_COUNT, 0i64);
        return Ok(Vec::new());
    }
    let dataset_hexes: Vec<String> = dataset_ids.iter().copied().map(uuid_hex::to_hex).collect();
    let n2 = Alias::new("n2");
    let claimed_outside = Query::select()
        .expr(Expr::val(1))
        .from_as(Alias::new("nodes"), n2.clone())
        .and_where(
            Expr::col((n2.clone(), node::Column::Slug))
                .equals((Alias::new("nodes"), node::Column::Slug)),
        )
        .and_where(Expr::col((n2, node::Column::DatasetId)).is_not_in(dataset_hexes.clone()))
        .to_owned();

    let rows: Vec<GraphNode> = node::Entity::find()
        .filter(node::Column::DatasetId.is_in(dataset_hexes))
        .filter(Expr::exists(claimed_outside).not())
        .order_by_asc(node::Column::CreatedAt)
        .all(db)
        .await
        .map_err(map_sea_err)?
        .into_iter()
        .map(GraphNode::from)
        .collect();
    Span::current().record(COGNEE_DB_ROW_COUNT, rows.len() as i64);
    Ok(rows)
}

/// Return the edge rows of `dataset_ids` whose `(source, target,
/// relationship)` triple no row of any other dataset claims; see
/// [`get_unique_nodes_for_datasets`]. Python's
/// `get_global_dataset_related_edges` for one dataset, by triple rather than
/// slug, as [`get_unique_edges_for_data`] explains.
#[instrument(
    name = "cognee.db.relational.graph_storage.get_unique_edges_for_datasets",
    level = "info",
    skip_all,
    fields(
        cognee.db.system = tracing::field::Empty,
        cognee.db.row_count = tracing::field::Empty,
    ),
    err,
)]
pub async fn get_unique_edges_for_datasets(
    db: &DatabaseConnection,
    dataset_ids: &[Uuid],
) -> Result<Vec<GraphEdge>, DatabaseError> {
    Span::current().record(COGNEE_DB_SYSTEM, database_system_label(db));
    if dataset_ids.is_empty() {
        Span::current().record(COGNEE_DB_ROW_COUNT, 0i64);
        return Ok(Vec::new());
    }
    let dataset_hexes: Vec<String> = dataset_ids.iter().copied().map(uuid_hex::to_hex).collect();
    let e2 = Alias::new("e2");
    let claimed_outside = Query::select()
        .expr(Expr::val(1))
        .from_as(Alias::new("edges"), e2.clone())
        .cond_where(same_artifact(Ledger::Edges, "e2", "edges"))
        .and_where(Expr::col((e2, edge::Column::DatasetId)).is_not_in(dataset_hexes.clone()))
        .to_owned();

    let rows: Vec<GraphEdge> = edge::Entity::find()
        .filter(edge::Column::DatasetId.is_in(dataset_hexes))
        .filter(Expr::exists(claimed_outside).not())
        .order_by_asc(edge::Column::CreatedAt)
        .all(db)
        .await
        .map_err(map_sea_err)?
        .into_iter()
        .map(GraphEdge::from)
        .collect();
    Span::current().record(COGNEE_DB_ROW_COUNT, rows.len() as i64);
    Ok(rows)
}

/// `EXISTS (SELECT 1 FROM nodes AS n WHERE n.slug = edges.<endpoint> AND ...)`:
/// whether some node row, narrowed by `narrow`, claims the edge row's
/// `endpoint`. Correlated, so both backends can plan it per edge row through
/// `ix_nodes_slug` (or `index_node_dataset_slug` when `narrow` pins the
/// dataset) instead of materializing a slug list.
fn endpoint_claimed(
    endpoint: edge::Column,
    narrow: impl FnOnce(&Alias) -> Option<Condition>,
) -> SimpleExpr {
    let n = Alias::new("n");
    let mut condition = Condition::all()
        .add(Expr::col((n.clone(), node::Column::Slug)).equals((Alias::new("edges"), endpoint)));
    if let Some(narrow) = narrow(&n) {
        condition = condition.add(narrow);
    }
    let claim = Query::select()
        .expr(Expr::val(1))
        .from_as(Alias::new("nodes"), n)
        .cond_where(condition)
        .to_owned();
    Expr::exists(claim)
}

/// The edge row's `endpoint` is exclusively owned by `(data_hex, dataset_hex)`:
/// that item's node rows claim it and no claimant node row (under `scope`)
/// does. This is exactly the set [`get_unique_nodes_for_data`] returns for the
/// same `scope`, which is the set a data-scoped delete detach-deletes from the
/// graph.
fn endpoint_exclusive_to(
    endpoint: edge::Column,
    data_hex: &str,
    dataset_hex: &str,
    scope: ClaimantScope,
) -> Condition {
    let owned_by_item = |n: &Alias| {
        Some(
            Condition::all()
                .add(Expr::col((n.clone(), node::Column::DatasetId)).eq(dataset_hex))
                .add(Expr::col((n.clone(), node::Column::DataId)).eq(data_hex)),
        )
    };
    let claimed_by_other = |n: &Alias| Some(claimed_elsewhere(n, scope, data_hex, dataset_hex));
    Condition::all()
        .add(endpoint_claimed(endpoint, owned_by_item))
        .add(endpoint_claimed(endpoint, claimed_by_other).not())
}

/// Selection predicate for the **legacy** structural edge rows (`is_part_of`,
/// `contains`, `made_from`, `is_a`, ...) that belong to `(data_id,
/// dataset_id)` although their `data_id` column is nil.
///
/// Cognify used to write those rows with a nil `data_id` ("structural edges
/// span multiple DataPoints"), so `data_id = :data` never selects them. Since
/// SDK-1694 O5a it writes one row per producing document, and since O6 no nil
/// row beside them: a document's own structural rows are selected by
/// [`get_unique_edges_for_data`], by triple, like any other edge of it. This
/// predicate is what still reads the nil rows a database written before then
/// holds. Their owner is recoverable from their endpoints: a row belongs to
/// the data item when *either* endpoint is exclusive to it (see
/// [`endpoint_exclusive_to`]), which reads the node rows as they are now,
/// per-document EntityType rows included. The delete detach-deletes every such
/// node from the graph, and a graph edge cannot outlive either of its
/// endpoints, so the row's edge is gone with the item whichever end was
/// exclusive. A chunk, summary or document is exclusive to one item. An entity
/// shared by several items is not, nor is an `EntityType` another item
/// declares or a legacy nil node row claims, so an edge joining two such nodes
/// keeps its row, and its claim on its retrieval text, until one of its
/// endpoints goes.
///
/// Because the predicate reads the node rows, it has to be evaluated before
/// the data item's node rows are deleted.
fn structural_edges_owned_by(data_hex: &str, dataset_hex: &str, scope: ClaimantScope) -> Condition {
    Condition::all()
        .add(edge::Column::DataId.eq(uuid_hex::to_hex(Uuid::nil())))
        .add(edge::Column::DatasetId.eq(dataset_hex))
        .add(
            Condition::any()
                .add(endpoint_exclusive_to(
                    edge::Column::SourceNodeId,
                    data_hex,
                    dataset_hex,
                    scope,
                ))
                .add(endpoint_exclusive_to(
                    edge::Column::DestinationNodeId,
                    data_hex,
                    dataset_hex,
                    scope,
                )),
        )
}

/// Whether an edge row still stands for a graph edge that may exist, and so
/// may claim an `EdgeType` retrieval text.
///
/// A row with a real `data_id` always does: it leaves the ledger with its data
/// item. A nil-`data_id` structural row does not, because no data-scoped delete
/// selected it before structural rows were attributed through their endpoints:
/// a database whose items were deleted earlier still holds their structural
/// rows, with every node row of both endpoints gone. Such a row can never be
/// selected again, and its graph edge was detach-deleted with its endpoints, so
/// counting it as a live claim would pin its text's `EdgeType` point forever.
///
/// The test is deliberately weak: a nil-`data_id` row is live while *either*
/// endpoint is claimed by any node row in any dataset. Every structural edge's
/// source is a chunk, summary, entity or entity type, and each of those gets a
/// node row in the same ledger write as the edge row, so a row whose edge is
/// still in the graph always has at least that claimed endpoint. Asking for
/// both endpoints would be stronger but unsafe: a document written before
/// documents got node rows would orphan every `is_part_of` row pointing at it.
fn edge_row_is_live_claim() -> Condition {
    Condition::any()
        .add(edge::Column::DataId.ne(uuid_hex::to_hex(Uuid::nil())))
        .add(endpoint_claimed(edge::Column::SourceNodeId, |_| None))
        .add(endpoint_claimed(edge::Column::DestinationNodeId, |_| None))
}

/// The legacy nil-`data_id` structural edge rows that belong to `(data_id,
/// dataset_id)` by their endpoints, with exclusivity decided under `scope`;
/// see [`structural_edges_owned_by`]. Empty for a ledger written since
/// SDK-1694 O6.
#[instrument(
    name = "cognee.db.relational.graph_storage.get_structural_edges_for_data",
    level = "info",
    skip_all,
    fields(
        cognee.db.system = tracing::field::Empty,
        cognee.db.row_count = tracing::field::Empty,
    ),
    err,
)]
pub async fn get_structural_edges_for_data(
    db: &DatabaseConnection,
    data_id: Uuid,
    dataset_id: Uuid,
    scope: ClaimantScope,
) -> Result<Vec<GraphEdge>, DatabaseError> {
    Span::current().record(COGNEE_DB_SYSTEM, database_system_label(db));
    let rows: Vec<GraphEdge> = edge::Entity::find()
        .filter(structural_edges_owned_by(
            &uuid_hex::to_hex(data_id),
            &uuid_hex::to_hex(dataset_id),
            scope,
        ))
        .all(db)
        .await
        .map_err(map_sea_err)?
        .into_iter()
        .map(GraphEdge::from)
        .collect();
    Span::current().record(COGNEE_DB_ROW_COUNT, rows.len() as i64);
    Ok(rows)
}

/// Slugs per `IN (…)` list of [`get_claimed_node_slugs`].
const CLAIMED_SLUG_BATCH: usize = 500;

/// The members of `slugs` that any node row still names, in `dataset_id`
/// when it is given and in any dataset otherwise. A legacy nil-`data_id` row
/// counts: it is a claim here as it is in the data-scoped delete.
///
/// What the hard delete's degree-one sweep keeps (SDK-1694 O6, O9): Python
/// removes a node only when no other ledger row names its slug
/// (`get_global_data_related_nodes`, a nil row included), and runs its
/// degree-one sweep only for data the ledger does not know
/// (`legacy_delete`). So a degree-one Entity or EntityType a surviving row
/// names — an ontology class another document reached, a type one entity
/// still has — is not an orphan; only a node no row names is.
#[instrument(
    name = "cognee.db.relational.graph_storage.get_claimed_node_slugs",
    level = "info",
    skip_all,
    fields(
        cognee.db.system = tracing::field::Empty,
        cognee.db.row_count = tracing::field::Empty,
    ),
    err,
)]
pub async fn get_claimed_node_slugs(
    db: &DatabaseConnection,
    slugs: &[Uuid],
    dataset_id: Option<Uuid>,
) -> Result<Vec<Uuid>, DatabaseError> {
    Span::current().record(COGNEE_DB_SYSTEM, database_system_label(db));
    let mut owned = BTreeSet::new();
    for batch in slugs.chunks(CLAIMED_SLUG_BATCH) {
        let mut query = node::Entity::find()
            .select_only()
            .column(node::Column::Slug)
            .distinct()
            .filter(node::Column::Slug.is_in(batch.iter().copied().map(uuid_hex::to_hex)));
        if let Some(dataset_id) = dataset_id {
            query = query.filter(node::Column::DatasetId.eq(uuid_hex::to_hex(dataset_id)));
        }
        let rows: Vec<String> = query.into_tuple().all(db).await.map_err(map_sea_err)?;
        for slug in rows {
            match uuid_hex::from_hex(&slug) {
                Ok(slug) => {
                    owned.insert(slug);
                }
                Err(error) => {
                    warn!(slug = %slug, "skipping a node row with an unparseable slug: {error}")
                }
            }
        }
    }
    Span::current().record(COGNEE_DB_ROW_COUNT, owned.len() as i64);
    Ok(owned.into_iter().collect())
}

/// Delete the provenance edge rows with these ids, returning how many went.
///
/// By id rather than by re-running a selection predicate, so a caller that
/// selected rows, acted on what they name, and then deletes them removes
/// exactly the rows it acted on: a row written in between is left for a later
/// delete instead of vanishing with no cleanup of its artifacts. Ids that no
/// longer exist are not an error; the count says how many did.
#[instrument(
    name = "cognee.db.relational.graph_storage.delete_edges_by_ids",
    level = "info",
    skip_all,
    fields(
        cognee.db.system = tracing::field::Empty,
        cognee.db.row_count = tracing::field::Empty,
    ),
    err,
)]
pub async fn delete_edges_by_ids(
    db: &DatabaseConnection,
    ids: &[Uuid],
) -> Result<u64, DatabaseError> {
    Span::current().record(COGNEE_DB_SYSTEM, database_system_label(db));
    let mut deleted = 0u64;
    if !ids.is_empty() {
        // One transaction, so a failure part-way through leaves every row.
        let txn = db.begin().await.map_err(map_sea_err)?;
        for batch in ids.chunks(PROVENANCE_INSERT_BATCH) {
            deleted += edge::Entity::delete_many()
                .filter(edge::Column::Id.is_in(batch.iter().map(|id| uuid_hex::to_hex(*id))))
                .exec(&txn)
                .await
                .map_err(map_sea_err)?
                .rows_affected;
        }
        txn.commit().await.map_err(map_sea_err)?;
    }
    Span::current().record(COGNEE_DB_ROW_COUNT, deleted as i64);
    Ok(deleted)
}

/// Every character Rust's `str::trim` strips: the Unicode `White_Space`
/// property. [`EdgeType::retrieval_text`] trims with it, so a SQL filter that
/// matches a row's text against candidate texts has to trim with the same set.
const UNICODE_WHITE_SPACE: &str = "\u{9}\u{A}\u{B}\u{C}\u{D}\u{20}\u{85}\u{A0}\u{1680}\
    \u{2000}\u{2001}\u{2002}\u{2003}\u{2004}\u{2005}\u{2006}\u{2007}\u{2008}\u{2009}\u{200A}\
    \u{2028}\u{2029}\u{202F}\u{205F}\u{3000}";

/// Exact point keys per query of [`candidate_texts_claimed_where`]. Each is
/// bound twice (one `IN` list per column), plus a fixed handful of fold
/// parameters, so 250 keeps a statement near 520 parameters, under SQLite's
/// `SQLITE_MAX_VARIABLE_NUMBER` on any build and far under Postgres' 65 535.
const CANDIDATE_TEXT_BATCH: usize = 250;

/// Non-ASCII characters whose Rust lowercase contains an ASCII character,
/// paired with that lowercase. The claim prefilter folds them in SQL before
/// lowering ASCII, because neither SQLite's `lower` (ASCII only) nor the
/// Postgres `translate` it uses would, and a row holding one would otherwise
/// fold to something its point key's pattern does not match. The test
/// `only_listed_non_ascii_chars_lowercase_to_ascii` pins the list to Unicode.
const SQL_PRE_FOLDS: [(&str, &str); 2] = [
    // KELVIN SIGN
    ("\u{212A}", "k"),
    // LATIN CAPITAL LETTER I WITH DOT ABOVE: the only multi-char lowercase
    ("\u{130}", "i\u{307}"),
];

/// The `LIKE … ESCAPE` character of the claim prefilter's patterns. Not a
/// backslash: Postgres' and SQLite's string rules for it differ.
const LIKE_ESCAPE: char = '!';

/// The most point keys [`candidate_texts_claimed_where`] matches with `LIKE`
/// patterns. Each costs one comparison per surviving row, where an exact key
/// costs none beyond the row's one `IN` lookup; past this many, one read of
/// every surviving row is cheaper.
const MAX_LIKE_KEYS: usize = 32;

/// The longest pattern the claim prefilter binds, in bytes. SQLite refuses a
/// `LIKE` pattern over `SQLITE_MAX_LIKE_PATTERN_LENGTH` (50 000 by default);
/// a candidate longer than this sends the lookup to the full read instead.
const MAX_LIKE_PATTERN_BYTES: usize = 25_000;

/// The `candidates` that edge rows surviving the deletion of
/// `(data_id, dataset_id)` still claim as `EdgeType` retrieval texts: those
/// whose point id a surviving row's retrieval text maps to, so a row with a
/// case or spacing variant of a candidate claims it (SDK-2001).
///
/// A row survives unless it is the item's own (`data_id`/`dataset_id` match) or
/// a structural row [`get_structural_edges_for_data`] attributes to it under
/// the same `scope`. Rows of the same data item in another dataset, and of
/// other items anywhere, survive; a nil-`data_id` row whose endpoints are both
/// gone does not claim anything (see [`edge_row_is_live_claim`]).
///
/// The `EdgeType` point id is many-to-one over edges (every `is_part_of` shares
/// one), so slug exclusivity does not say whether the point may go; a caller
/// keeps the point of every text returned here. See
/// [`get_edge_retrieval_texts_claimed_outside_run`] for the run-scoped sibling
/// and [`get_edge_retrieval_texts_claimed_outside_datasets`] for the dataset
/// one; [`candidate_texts_claimed_where`] says which rows are read.
#[instrument(
    name = "cognee.db.relational.graph_storage.get_edge_retrieval_texts_claimed_outside_data",
    level = "info",
    skip_all,
    fields(
        cognee.db.system = tracing::field::Empty,
        cognee.db.row_count = tracing::field::Empty,
    ),
    err,
)]
pub async fn get_edge_retrieval_texts_claimed_outside_data(
    db: &DatabaseConnection,
    data_id: Uuid,
    dataset_id: Uuid,
    scope: ClaimantScope,
    candidates: &[String],
) -> Result<Vec<String>, DatabaseError> {
    Span::current().record(COGNEE_DB_SYSTEM, database_system_label(db));
    let data_hex = uuid_hex::to_hex(data_id);
    let dataset_hex = uuid_hex::to_hex(dataset_id);
    let surviving = || {
        Condition::all()
            .add(
                Condition::any()
                    .add(edge::Column::DataId.ne(&data_hex))
                    .add(edge::Column::DatasetId.ne(&dataset_hex)),
            )
            .add(structural_edges_owned_by(&data_hex, &dataset_hex, scope).not())
            .add(edge_row_is_live_claim())
    };
    let claimed = candidate_texts_claimed_where(db, surviving, candidates).await?;
    Span::current().record(COGNEE_DB_ROW_COUNT, claimed.len() as i64);
    Ok(claimed)
}

/// The subset of `candidates` (`EdgeType` retrieval texts) that edge rows
/// *outside* `dataset_ids` still claim: what a delete of those datasets must
/// keep the `EdgeType` point of.
///
/// The dataset-delete sibling of
/// [`get_edge_retrieval_texts_claimed_outside_data`]: every row of another
/// dataset survives the delete, and a nil-`data_id` row whose endpoints are
/// all gone claims nothing ([`edge_row_is_live_claim`]). Python keeps no such
/// check on this path (`delete_from_graph_and_vector` deletes the point of
/// every deleted edge's text); Rust keeps the stricter one its data-scoped
/// delete and run sweep already apply, because the point is many-to-one over
/// edges and every dataset shares the structural ones (`is_part_of`, ...).
#[instrument(
    name = "cognee.db.relational.graph_storage.get_edge_retrieval_texts_claimed_outside_datasets",
    level = "info",
    skip_all,
    fields(
        cognee.db.system = tracing::field::Empty,
        cognee.db.row_count = tracing::field::Empty,
    ),
    err,
)]
pub async fn get_edge_retrieval_texts_claimed_outside_datasets(
    db: &DatabaseConnection,
    dataset_ids: &[Uuid],
    candidates: &[String],
) -> Result<Vec<String>, DatabaseError> {
    Span::current().record(COGNEE_DB_SYSTEM, database_system_label(db));
    let dataset_hexes: Vec<String> = dataset_ids.iter().copied().map(uuid_hex::to_hex).collect();
    let surviving = || {
        Condition::all()
            .add(edge::Column::DatasetId.is_not_in(dataset_hexes.clone()))
            .add(edge_row_is_live_claim())
    };
    let claimed = candidate_texts_claimed_where(db, surviving, candidates).await?;
    Span::current().record(COGNEE_DB_ROW_COUNT, claimed.len() as i64);
    Ok(claimed)
}

/// The subset of `candidates` (`EdgeType` retrieval texts) that any edge row
/// still claims, in `dataset_id` when given and in any dataset otherwise.
///
/// What the hard delete's degree-one sweep weighs before it frees the
/// `EdgeType` points of the edges that go with the nodes it removes (SDK-709):
/// it runs after the delete has removed its own rows, so every row left is a
/// survivor. A nil-`data_id` row whose endpoints are both gone claims nothing
/// ([`edge_row_is_live_claim`]). `dataset_id` narrows the claims to one
/// dataset under per-dataset storage, as [`get_claimed_node_slugs`] does.
#[instrument(
    name = "cognee.db.relational.graph_storage.get_edge_retrieval_texts_claimed",
    level = "info",
    skip_all,
    fields(
        cognee.db.system = tracing::field::Empty,
        cognee.db.row_count = tracing::field::Empty,
    ),
    err,
)]
pub async fn get_edge_retrieval_texts_claimed(
    db: &DatabaseConnection,
    dataset_id: Option<Uuid>,
    candidates: &[String],
) -> Result<Vec<String>, DatabaseError> {
    Span::current().record(COGNEE_DB_SYSTEM, database_system_label(db));
    let dataset_hex = dataset_id.map(uuid_hex::to_hex);
    let surviving = || {
        let mut condition = Condition::all().add(edge_row_is_live_claim());
        if let Some(dataset_hex) = &dataset_hex {
            condition = condition.add(edge::Column::DatasetId.eq(dataset_hex.clone()));
        }
        condition
    };
    let claimed = candidate_texts_claimed_where(db, surviving, candidates).await?;
    Span::current().record(COGNEE_DB_ROW_COUNT, claimed.len() as i64);
    Ok(claimed)
}

/// The members of `candidates` whose `EdgeType` point id some edge row
/// matching `surviving()` maps to: the row's retrieval text hashes to the same
/// point, so it claims that point whatever its case, spacing or apostrophes
/// (SDK-2001). A row's text is derived exactly as [`retrieval_texts_where`]
/// always does and compared on [`EdgeType::point_id_for`], the derivation the
/// writer applies.
///
/// Only rows that could map to a candidate's point are read. The point id
/// hashes the trimmed text after [`normalize_identifier`] (lowercase, spaces
/// to `_`, apostrophes removed), so the SQL folds each row's trimmed
/// `relationship_name` and `edge_text` the same way ([`claim_fold_sql`]) and
/// selects a superset of the rows that map to a candidate's point, which the
/// Rust comparison then narrows:
///
/// - A point key made only of characters the SQL folds exactly
///   ([`is_claim_literal`]: ASCII, or uncased, which covers English and CJK
///   text) is matched with `fold(x) IN (keys)`, one hashed lookup per row per
///   batch of [`CANDIDATE_TEXT_BATCH`] keys, as the exact-text filter before
///   it was.
/// - A key holding a non-ASCII cased letter (`ü`, `σ`, `ж`) is matched with a
///   `LIKE` pattern ([`claim_like_pattern`]), which costs one comparison per
///   row per such key, so at most [`MAX_LIKE_KEYS`] of them are asked that way.
///
/// With more such keys than that, a candidate too long for a `LIKE` pattern,
/// or a backend with no JSON extraction, it reads every surviving row once
/// instead, which gives the same answer.
async fn candidate_texts_claimed_where(
    db: &DatabaseConnection,
    surviving: impl Fn() -> Condition,
    candidates: &[String],
) -> Result<Vec<String>, DatabaseError> {
    // Candidate texts by point id, with the normalised key the id hashes.
    let mut by_point: BTreeMap<Uuid, (String, Vec<&str>)> = BTreeMap::new();
    for candidate in candidates {
        let Some(point) = EdgeType::point_id_for(Some(candidate), "") else {
            continue;
        };
        by_point
            .entry(point)
            .or_insert_with(|| {
                let text = EdgeType::retrieval_text(Some(candidate), "");
                (normalize_identifier(&text), Vec::new())
            })
            .1
            .push(candidate.as_str());
    }
    if by_point.is_empty() {
        return Ok(Vec::new());
    }

    let mut claimed_points = BTreeSet::new();
    let mut weigh = |texts: Vec<String>| {
        for text in texts {
            if let Some(point) = EdgeType::point_id_for(Some(&text), "")
                && by_point.contains_key(&point)
            {
                claimed_points.insert(point);
            }
        }
    };

    let mut exact: Vec<&str> = Vec::new();
    let mut patterns: Vec<String> = Vec::new();
    for (key, _) in by_point.values() {
        if key.chars().all(is_claim_literal) {
            exact.push(key);
        } else {
            patterns.push(claim_like_pattern(key));
        }
    }
    let backend = db.get_database_backend();
    let edge_text = edge_text_sql(backend).filter(|_| {
        patterns.len() <= MAX_LIKE_KEYS
            && patterns.iter().all(|p| p.len() <= MAX_LIKE_PATTERN_BYTES)
    });
    match edge_text {
        Some(edge_text) => {
            for batch in exact.chunks(CANDIDATE_TEXT_BATCH) {
                let may_claim = claim_key_prefilter(backend, edge_text, batch);
                weigh(retrieval_texts_where(db, surviving().add(may_claim)).await?);
            }
            if !patterns.is_empty() {
                let may_claim = claim_pattern_prefilter(backend, edge_text, &patterns);
                weigh(retrieval_texts_where(db, surviving().add(may_claim)).await?);
            }
        }
        None => weigh(retrieval_texts_where(db, surviving()).await?),
    }

    let claimed: BTreeSet<&str> = by_point
        .iter()
        .filter(|(point, _)| claimed_points.contains(*point))
        .flat_map(|(_, (_, texts))| texts.iter().copied())
        .collect();
    Ok(claimed.into_iter().map(str::to_string).collect())
}

/// Whether the claim prefilter's SQL fold ([`claim_fold_sql`]) produces `c`
/// from exactly the stored characters Rust's lowercase does: an ASCII
/// character (the fold lowers ASCII exactly as Rust does), or one with no
/// case mapping either way, which no other character lowercases to (the test
/// `only_uncased_chars_are_literal_in_claim_patterns` checks every character).
/// Any other character of a point key may come from several stored
/// characters (`ü` from `ü` or `Ü`), which the SQL cannot fold portably.
fn is_claim_literal(c: char) -> bool {
    fn only(mut mapped: impl Iterator<Item = char>, c: char) -> bool {
        mapped.next() == Some(c) && mapped.next().is_none()
    }
    c.is_ascii() || (only(c.to_lowercase(), c) && only(c.to_uppercase(), c))
}

/// The `LIKE` pattern (escape [`LIKE_ESCAPE`]) a row's folded text matches
/// whenever its point key is `key`: `%`, `_` and the escape are escaped, and
/// each run of characters [`is_claim_literal`] refuses becomes one `%`. `%`
/// rather than the one-character `_`, so the pattern stays a superset where a
/// stored character folds to a different length or `_` counts bytes (a
/// Postgres database in `SQL_ASCII`).
fn claim_like_pattern(key: &str) -> String {
    let mut pattern = String::with_capacity(key.len());
    let mut after_wildcard = false;
    for c in key.chars() {
        match c {
            '%' | '_' | LIKE_ESCAPE => {
                pattern.push(LIKE_ESCAPE);
                pattern.push(c);
                after_wildcard = false;
            }
            c if is_claim_literal(c) => {
                pattern.push(c);
                after_wildcard = false;
            }
            _ if after_wildcard => {}
            _ => {
                pattern.push('%');
                after_wildcard = true;
            }
        }
    }
    pattern
}

/// Bound values for a custom SQL fragment, numbered in the order they appear
/// in the SQL text: `?` on SQLite, `$n` on Postgres.
struct ClaimBinds {
    postgres: bool,
    values: Vec<String>,
}

impl ClaimBinds {
    fn new(backend: DbBackend) -> Self {
        Self {
            postgres: backend == DbBackend::Postgres,
            values: Vec::new(),
        }
    }

    fn bind(&mut self, value: &str) -> String {
        self.values.push(value.to_string());
        if self.postgres {
            format!("${}", self.values.len())
        } else {
            "?".to_string()
        }
    }

    fn into_expr(self, sql: String) -> SimpleExpr {
        Expr::cust_with_values(sql, self.values)
    }
}

/// The SQL fold of `column`: the mirror of
/// `normalize_identifier(retrieval_text(column))` the claim prefilters match
/// keys against. Trim [`UNICODE_WHITE_SPACE`], apply [`SQL_PRE_FOLDS`], lower
/// ASCII (`lower` on SQLite, which lowers nothing else; `translate` on
/// Postgres, whose `lower` follows the database locale), then spaces to `_`
/// and apostrophes removed.
fn claim_fold_sql(binds: &mut ClaimBinds, column: &str) -> String {
    let trim = if binds.postgres { "btrim" } else { "trim" };
    let mut sql = format!("{trim}({column}, {})", binds.bind(UNICODE_WHITE_SPACE));
    for (from, to) in SQL_PRE_FOLDS {
        let from = binds.bind(from);
        let to = binds.bind(to);
        sql = format!("replace({sql}, {from}, {to})");
    }
    sql = if binds.postgres {
        let upper = binds.bind("ABCDEFGHIJKLMNOPQRSTUVWXYZ");
        let lower = binds.bind("abcdefghijklmnopqrstuvwxyz");
        format!("translate({sql}, {upper}, {lower})")
    } else {
        format!("lower({sql})")
    };
    let space = binds.bind(" ");
    let underscore = binds.bind("_");
    sql = format!("replace({sql}, {space}, {underscore})");
    let apostrophe = binds.bind("'");
    let nothing = binds.bind("");
    format!("replace({sql}, {apostrophe}, {nothing})")
}

/// SQL that is true for every edge row whose `relationship_name` or
/// `edge_text` (the backend's `edge_text_sql`) folds ([`claim_fold_sql`]) to
/// one of `keys`, each made only of [`is_claim_literal`] characters:
/// `fold(relationship_name) IN (…) OR fold(edge_text) IN (…)`.
fn claim_key_prefilter(backend: DbBackend, edge_text: &str, keys: &[&str]) -> SimpleExpr {
    let mut binds = ClaimBinds::new(backend);
    let in_list = |column: &str, binds: &mut ClaimBinds| {
        let folded = claim_fold_sql(binds, column);
        let keys = keys
            .iter()
            .map(|key| binds.bind(key))
            .collect::<Vec<_>>()
            .join(", ");
        format!("{folded} IN ({keys})")
    };
    let relationship = in_list("relationship_name", &mut binds);
    let edge_text = in_list(&format!("({edge_text})"), &mut binds);
    binds.into_expr(format!("({relationship} OR {edge_text})"))
}

/// SQL that is true for every edge row whose `relationship_name` or
/// `edge_text` folds ([`claim_fold_sql`]) to a match of one of `patterns`:
///
/// ```sql
/// EXISTS (SELECT 1 FROM (VALUES (?), …) AS claim_patterns
///         WHERE fold(relationship_name) LIKE claim_patterns.column1 ESCAPE ?
///            OR fold(edge_text)         LIKE claim_patterns.column1 ESCAPE ?)
/// ```
///
/// One `VALUES` list keeps the expression depth flat in the number of
/// patterns (both backends name its column `column1`).
fn claim_pattern_prefilter(backend: DbBackend, edge_text: &str, patterns: &[String]) -> SimpleExpr {
    let mut binds = ClaimBinds::new(backend);
    let rows = patterns
        .iter()
        .map(|pattern| format!("({})", binds.bind(pattern)))
        .collect::<Vec<_>>()
        .join(", ");
    let escape = LIKE_ESCAPE.to_string();
    let relationship = claim_fold_sql(&mut binds, "relationship_name");
    let relationship_escape = binds.bind(&escape);
    let edge_text = claim_fold_sql(&mut binds, &format!("({edge_text})"));
    let edge_text_escape = binds.bind(&escape);
    binds.into_expr(format!(
        "EXISTS (SELECT 1 FROM (VALUES {rows}) AS claim_patterns \
         WHERE {relationship} LIKE claim_patterns.column1 ESCAPE {relationship_escape} \
         OR {edge_text} LIKE claim_patterns.column1 ESCAPE {edge_text_escape})"
    ))
}

// ---------------------------------------------------------------------------
// Run-scoped provenance queries
// ---------------------------------------------------------------------------

/// The provenance rows one sweep owns: this run, in this dataset, optionally
/// narrowed to these data items.
///
/// Every run-scoped query below takes this and nothing else, so selection,
/// exclusivity and deletion can never drift apart.
///
/// `pipeline_run_id` is the run *correlation* id (`pipeline_runs.pipeline_run_id`),
/// not the `pipeline_runs.id` row key — `pipeline_runs` holds one row per status
/// transition, so only the correlation id identifies a run.
#[derive(Debug, Clone, Copy)]
pub struct RunScope<'a> {
    pub pipeline_run_id: Uuid,
    pub dataset_id: Uuid,
    /// `None` selects every data item the run touched in this dataset;
    /// `Some(ids)` narrows to those items — and to the run's nil-`data_id`
    /// rows of the artifacts only they produced (SDK-1694 O5b) — and
    /// `Some(&[])` selects nothing.
    pub data_ids: Option<&'a [Uuid]>,
}

impl<'a> RunScope<'a> {
    /// Everything the run created in `dataset_id`.
    pub fn whole_run(pipeline_run_id: Uuid, dataset_id: Uuid) -> Self {
        Self {
            pipeline_run_id,
            dataset_id,
            data_ids: None,
        }
    }

    /// Only what the run created for `data_ids` in `dataset_id`.
    pub fn for_data(pipeline_run_id: Uuid, dataset_id: Uuid, data_ids: &'a [Uuid]) -> Self {
        Self {
            pipeline_run_id,
            dataset_id,
            data_ids: Some(data_ids),
        }
    }

    /// An empty narrowing set selects no rows at all — distinct from `None`,
    /// which selects the whole run.
    fn selects_nothing(&self) -> bool {
        matches!(self.data_ids, Some(ids) if ids.is_empty())
    }

    fn run_hex(&self) -> String {
        uuid_hex::to_hex(self.pipeline_run_id)
    }

    fn dataset_hex(&self) -> String {
        uuid_hex::to_hex(self.dataset_id)
    }

    fn data_hexes(&self) -> Option<Vec<String>> {
        self.data_ids
            .map(|ids| ids.iter().copied().map(uuid_hex::to_hex).collect())
    }
}

/// Which ledger table a run-scoped query reads, and the columns that make two
/// of its rows name the same artifact.
#[derive(Clone, Copy)]
enum Ledger {
    /// `nodes`: one artifact per `slug` (the graph node id).
    Nodes,
    /// `edges`: one artifact per `(source, target, relationship)`. Not the
    /// slug, which every `is_a` row (every row of one relationship) shares.
    Edges,
}

impl Ledger {
    fn table(self) -> &'static str {
        match self {
            Self::Nodes => "nodes",
            Self::Edges => "edges",
        }
    }

    fn key(self) -> &'static [&'static str] {
        match self {
            Self::Nodes => &["slug"],
            Self::Edges => &["source_node_id", "destination_node_id", "relationship_name"],
        }
    }
}

fn ledger_col(table: &str, column: &str) -> Expr {
    Expr::col((Alias::new(table), Alias::new(column)))
}

/// The row of `ledger` referred to as `inner` names the same artifact as the
/// one referred to as `outer`: the same [`Ledger::key`].
fn same_artifact(ledger: Ledger, inner: &str, outer: &str) -> Condition {
    ledger.key().iter().fold(Condition::all(), |cond, column| {
        cond.add(ledger_col(inner, column).equals((Alias::new(outer), Alias::new(*column))))
    })
}

/// Whether the row of `ledger` referred to as `outer` is a **nil row an
/// item-scoped sweep takes with it** (SDK-1694 O5b).
///
/// Between O5a and O6 an EntityType, a structural edge and an ontology-first
/// entity carried one ledger row per producing document **and** a row with
/// the nil `data_id`, the guard the data-scoped delete read; since O6 cognify
/// writes the nil row only for an artifact no document is known to have
/// produced, but a database written before then holds them. A `data_id IN (…)`
/// selection never selects the nil row, so without this an item-scoped sweep
/// removed the failed document's rows while the run's nil row went on
/// claiming the artifact: a type only the failed document declared outlived
/// it.
///
/// A nil row goes with the sweep when both hold (the caller adds that it is
/// this run's and this dataset's):
///
/// - a row of the same artifact (the [`Ledger::key`]) is **swept**: this
///   run's, in this dataset, naming one of the swept items. A nil row no
///   swept document shares — a DLT schema node, a legacy row — is a run-level
///   artifact the item scope says nothing about, so it stays;
/// - **no row with a non-nil `data_id` survives the sweep** for the same
///   artifact in this dataset: another run's, a `NULL`-run row, or one naming
///   an item outside the swept set. Such a row means a document still holds
///   the artifact, and the nil row goes on guarding it.
///
/// Correlated `EXISTS` subqueries over the predicate, never an `IN` list of
/// row ids, for the reason [`get_unique_nodes_for_run`] gives.
fn swept_nil_row(
    scope: &RunScope<'_>,
    data_hexes: &[String],
    ledger: Ledger,
    outer: &str,
) -> Condition {
    let nil = uuid_hex::to_hex(Uuid::nil());
    let same_artifact = |inner: &str| same_artifact(ledger, inner, outer);
    let swept_sibling = Query::select()
        .expr(Expr::val(1))
        .from_as(Alias::new(ledger.table()), Alias::new("swept_sibling"))
        .cond_where(
            same_artifact("swept_sibling")
                .add(ledger_col("swept_sibling", "pipeline_run_id").eq(scope.run_hex()))
                .add(ledger_col("swept_sibling", "dataset_id").eq(scope.dataset_hex()))
                .add(ledger_col("swept_sibling", "data_id").is_in(data_hexes.to_vec())),
        )
        .to_owned();
    // `IS NULL` is not redundant with `<> :run`; see `get_unique_nodes_for_run`.
    let kept_sibling = Query::select()
        .expr(Expr::val(1))
        .from_as(Alias::new(ledger.table()), Alias::new("kept_sibling"))
        .cond_where(
            same_artifact("kept_sibling")
                .add(ledger_col("kept_sibling", "dataset_id").eq(scope.dataset_hex()))
                .add(ledger_col("kept_sibling", "data_id").ne(nil.clone()))
                .add(
                    Condition::any()
                        .add(ledger_col("kept_sibling", "pipeline_run_id").is_null())
                        .add(ledger_col("kept_sibling", "pipeline_run_id").ne(scope.run_hex()))
                        .add(ledger_col("kept_sibling", "data_id").is_not_in(data_hexes.to_vec())),
                ),
        )
        .to_owned();
    Condition::all()
        .add(ledger_col(outer, "data_id").eq(nil))
        .add(Expr::exists(swept_sibling))
        .add(Expr::exists(kept_sibling).not())
}

/// The selection predicate over `ledger`, its rows referred to as `outer`:
/// `pipeline_run_id = :run AND dataset_id = :dataset [AND (data_id IN
/// (:data…) OR the row is a swept nil row)]` — see [`swept_nil_row`].
///
/// `pipeline_run_id = :run` is NULL-safe by construction — a `NULL` column
/// never equals anything — so rows written before run ownership existed drop
/// out of every select and every delete without a special case.
fn run_selection(scope: &RunScope<'_>, ledger: Ledger, outer: &str) -> Condition {
    let mut cond = Condition::all()
        .add(ledger_col(outer, "pipeline_run_id").eq(scope.run_hex()))
        .add(ledger_col(outer, "dataset_id").eq(scope.dataset_hex()));
    if let Some(data_hexes) = scope.data_hexes() {
        cond = cond.add(
            Condition::any()
                .add(ledger_col(outer, "data_id").is_in(data_hexes.clone()))
                .add(swept_nil_row(scope, &data_hexes, ledger, outer)),
        );
    }
    cond
}

/// The negation of [`run_selection`] for the row referred to as `alias`: a
/// row **outside** the scope — another run, a `NULL` run, another dataset,
/// or (when narrowed) a row naming no swept item that is not one of the nil
/// rows the sweep takes.
///
/// `IS NULL` is NOT redundant with `<> :run`: `NULL <> :run` evaluates to
/// NULL, not TRUE, so without it an artifact also claimed by a pre-ownership
/// row would look unclaimed and a sweep would delete what predates every run.
fn outside_run(scope: &RunScope<'_>, ledger: Ledger, alias: &str) -> Condition {
    let mut outside = Condition::any()
        .add(ledger_col(alias, "pipeline_run_id").is_null())
        .add(ledger_col(alias, "pipeline_run_id").ne(scope.run_hex()))
        .add(ledger_col(alias, "dataset_id").ne(scope.dataset_hex()));
    if let Some(data_hexes) = scope.data_hexes() {
        outside = outside.add(
            Condition::all()
                .add(ledger_col(alias, "data_id").is_not_in(data_hexes.clone()))
                .add(swept_nil_row(scope, &data_hexes, ledger, alias).not()),
        );
    }
    outside
}

/// The selection predicate over `nodes`; see [`run_selection`].
fn node_selection(scope: &RunScope<'_>) -> Condition {
    run_selection(scope, Ledger::Nodes, Ledger::Nodes.table())
}

/// The selection predicate over `edges`; see [`run_selection`].
fn edge_selection(scope: &RunScope<'_>) -> Condition {
    run_selection(scope, Ledger::Edges, Ledger::Edges.table())
}

/// Return the provenance nodes the run owns within `scope`.
#[instrument(
    name = "cognee.db.relational.graph_storage.get_nodes_for_run",
    level = "info",
    skip_all,
    fields(
        cognee.db.system = tracing::field::Empty,
        cognee.db.row_count = tracing::field::Empty,
    ),
    err,
)]
pub async fn get_nodes_for_run(
    db: &DatabaseConnection,
    scope: &RunScope<'_>,
) -> Result<Vec<GraphNode>, DatabaseError> {
    Span::current().record(COGNEE_DB_SYSTEM, database_system_label(db));
    if scope.selects_nothing() {
        Span::current().record(COGNEE_DB_ROW_COUNT, 0i64);
        return Ok(Vec::new());
    }
    let rows: Vec<GraphNode> = node::Entity::find()
        .filter(node_selection(scope))
        .order_by_asc(node::Column::CreatedAt)
        .all(db)
        .await
        .map_err(map_sea_err)?
        .into_iter()
        .map(GraphNode::from)
        .collect();
    Span::current().record(COGNEE_DB_ROW_COUNT, rows.len() as i64);
    Ok(rows)
}

/// Return the provenance edges the run owns within `scope`.
#[instrument(
    name = "cognee.db.relational.graph_storage.get_edges_for_run",
    level = "info",
    skip_all,
    fields(
        cognee.db.system = tracing::field::Empty,
        cognee.db.row_count = tracing::field::Empty,
    ),
    err,
)]
pub async fn get_edges_for_run(
    db: &DatabaseConnection,
    scope: &RunScope<'_>,
) -> Result<Vec<GraphEdge>, DatabaseError> {
    Span::current().record(COGNEE_DB_SYSTEM, database_system_label(db));
    if scope.selects_nothing() {
        Span::current().record(COGNEE_DB_ROW_COUNT, 0i64);
        return Ok(Vec::new());
    }
    let rows: Vec<GraphEdge> = edge::Entity::find()
        .filter(edge_selection(scope))
        .order_by_asc(edge::Column::CreatedAt)
        .all(db)
        .await
        .map_err(map_sea_err)?
        .into_iter()
        .map(GraphEdge::from)
        .collect();
    Span::current().record(COGNEE_DB_ROW_COUNT, rows.len() as i64);
    Ok(rows)
}

/// Return the nodes of [`get_nodes_for_run`] whose `slug` — the graph store's
/// real node id — is claimed by no row *outside* `scope`.
///
/// "Outside" is the negation of the selection predicate: another run, a `NULL`
/// run, another dataset, or (when narrowed) a data item this sweep is keeping.
/// Only those rows are safe to remove from the graph and vector stores.
///
/// Rows of every other dataset are claimants, as they are for
/// [`get_unique_nodes_for_data`] under [`ClaimantScope::AnyDataset`]. With one
/// graph store shared by every dataset, `slug` is the content-addressed graph
/// node id, so two datasets mentioning the same entity share one physical node;
/// deleting it while another dataset's ownership row still names it would
/// corrupt that dataset. Leaving an extra artifact behind is recoverable —
/// a later sweep or a dataset delete removes it — so the predicate errs that
/// way.
///
/// The check is a correlated `NOT EXISTS` over the *predicate*, never over a
/// list of the selected row ids: a large run owns millions of rows and an
/// `IN (…)` of ids would blow past SQLite's `SQLITE_MAX_VARIABLE_NUMBER` and
/// Postgres' 65 535. No `n2.id <> nodes.id` term is needed — the four
/// disjuncts *are* the negation of the selection, so every selected row (the
/// outer row included) fails all of them.
#[instrument(
    name = "cognee.db.relational.graph_storage.get_unique_nodes_for_run",
    level = "info",
    skip_all,
    fields(
        cognee.db.system = tracing::field::Empty,
        cognee.db.row_count = tracing::field::Empty,
    ),
    err,
)]
pub async fn get_unique_nodes_for_run(
    db: &DatabaseConnection,
    scope: &RunScope<'_>,
) -> Result<Vec<GraphNode>, DatabaseError> {
    Span::current().record(COGNEE_DB_SYSTEM, database_system_label(db));
    if scope.selects_nothing() {
        Span::current().record(COGNEE_DB_ROW_COUNT, 0i64);
        return Ok(Vec::new());
    }
    let n2 = Alias::new("n2");
    let outside = outside_run(scope, Ledger::Nodes, "n2");

    let claimed = Query::select()
        .expr(Expr::val(1))
        .from_as(Alias::new("nodes"), n2.clone())
        .cond_where(
            Condition::all()
                .add(
                    Expr::col((n2.clone(), node::Column::Slug))
                        .equals((Alias::new("nodes"), node::Column::Slug)),
                )
                .add(outside),
        )
        .to_owned();

    let rows: Vec<GraphNode> = node::Entity::find()
        .filter(node_selection(scope))
        .filter(Expr::exists(claimed).not())
        .order_by_asc(node::Column::CreatedAt)
        .all(db)
        .await
        .map_err(map_sea_err)?
        .into_iter()
        .map(GraphNode::from)
        .collect();
    Span::current().record(COGNEE_DB_ROW_COUNT, rows.len() as i64);
    Ok(rows)
}

/// Return the edges of [`get_edges_for_run`] whose `(source, target,
/// relationship)` triple is claimed by no row outside `scope`; see
/// [`get_unique_nodes_for_run`] for the reasoning and
/// [`get_unique_edges_for_data`] for why not the slug.
#[instrument(
    name = "cognee.db.relational.graph_storage.get_unique_edges_for_run",
    level = "info",
    skip_all,
    fields(
        cognee.db.system = tracing::field::Empty,
        cognee.db.row_count = tracing::field::Empty,
    ),
    err,
)]
pub async fn get_unique_edges_for_run(
    db: &DatabaseConnection,
    scope: &RunScope<'_>,
) -> Result<Vec<GraphEdge>, DatabaseError> {
    Span::current().record(COGNEE_DB_SYSTEM, database_system_label(db));
    if scope.selects_nothing() {
        Span::current().record(COGNEE_DB_ROW_COUNT, 0i64);
        return Ok(Vec::new());
    }
    let e2 = Alias::new("e2");
    let outside = outside_run(scope, Ledger::Edges, "e2");

    let claimed = Query::select()
        .expr(Expr::val(1))
        .from_as(Alias::new("edges"), e2)
        .cond_where(same_artifact(Ledger::Edges, "e2", "edges").add(outside))
        .to_owned();

    let rows: Vec<GraphEdge> = edge::Entity::find()
        .filter(edge_selection(scope))
        .filter(Expr::exists(claimed).not())
        .order_by_asc(edge::Column::CreatedAt)
        .all(db)
        .await
        .map_err(map_sea_err)?
        .into_iter()
        .map(GraphEdge::from)
        .collect();
    Span::current().record(COGNEE_DB_ROW_COUNT, rows.len() as i64);
    Ok(rows)
}

/// The `EdgeType` retrieval texts edge rows *outside* `scope` still claim.
///
/// A second exclusivity check, for a second identity. The
/// `EdgeType_relationship_name` vector point is keyed on an edge's *retrieval
/// text*, not on its slug, and that key is many-to-one over edges: every `is_a`
/// edge in the store shares one point. So slug exclusivity — what
/// [`get_unique_edges_for_run`] answers — says nothing about whether that point
/// may go, and a sweep of one file's `is_a` edge would strip the point every
/// surviving `is_a` edge still needs. Callers subtract this set before issuing
/// any `EdgeType` delete.
///
/// Each row's text is derived exactly as cognify derived the point's key:
/// [`EdgeType::retrieval_text`] over the row's `edge_text` attribute and its
/// `relationship_name` column — the same derivation the delete lane uses to
/// compute the candidate ids. Reading the column alone is not enough: custom
/// graph-model field edges all carry the field name (`"employees"`) in the
/// column and their stamped text only in `attributes.edge_text`, so a column
/// read would leave every such outside edge's point unprotected.
///
/// "Outside" is the same negation [`get_unique_nodes_for_run`] uses, but
/// *uncorrelated*, rather than a per-row `NOT EXISTS` or an `IN` list of
/// candidate texts — a run owns one text per edge, and that list would blow
/// past SQLite's `SQLITE_MAX_VARIABLE_NUMBER` and Postgres' 65 535. It runs as
/// one `SELECT DISTINCT` of `(relationship_name, edge_text)` pairs, with the
/// string `edge_text` pulled out of the JSON attributes by the backend
/// ([`edge_text_sql`]) so neither duplicate rows nor attribute blobs cross the
/// wire; the retrieval text is then derived from each pair here. A backend
/// with no JSON extraction falls back to reading the attributes and
/// deduplicating in Rust.
///
/// No `selects_nothing` early return, deliberately: an empty selection makes
/// every row an outside row, and "everything is claimed" is both the honest and
/// the safe answer. A caller with nothing to filter should skip the call.
#[instrument(
    name = "cognee.db.relational.graph_storage.get_edge_retrieval_texts_claimed_outside_run",
    level = "info",
    skip_all,
    fields(
        cognee.db.system = tracing::field::Empty,
        cognee.db.row_count = tracing::field::Empty,
    ),
    err,
)]
pub async fn get_edge_retrieval_texts_claimed_outside_run(
    db: &DatabaseConnection,
    scope: &RunScope<'_>,
) -> Result<Vec<String>, DatabaseError> {
    Span::current().record(COGNEE_DB_SYSTEM, database_system_label(db));

    let outside = outside_run(scope, Ledger::Edges, Ledger::Edges.table());

    let texts = retrieval_texts_where(db, outside).await?;
    Span::current().record(COGNEE_DB_ROW_COUNT, texts.len() as i64);
    Ok(texts)
}

/// The distinct `EdgeType` retrieval texts of the edge rows matching `filter`,
/// derived exactly as cognify derived the point's key; see
/// [`get_edge_retrieval_texts_claimed_outside_run`] for why it runs as a
/// `SELECT DISTINCT` of `(relationship_name, edge_text)` pairs.
async fn retrieval_texts_where(
    db: &DatabaseConnection,
    filter: Condition,
) -> Result<Vec<String>, DatabaseError> {
    let pairs: Vec<(String, Option<String>)> = match edge_text_sql(db.get_database_backend()) {
        Some(edge_text) => edge::Entity::find()
            .select_only()
            .column(edge::Column::RelationshipName)
            .column_as(Expr::cust(edge_text), "edge_text")
            .distinct()
            .filter(filter)
            .into_tuple::<(String, Option<String>)>()
            .all(db)
            .await
            .map_err(map_sea_err)?,
        None => edge::Entity::find()
            .select_only()
            .column(edge::Column::RelationshipName)
            .column(edge::Column::Attributes)
            .filter(filter)
            .into_tuple::<(String, Option<serde_json::Value>)>()
            .all(db)
            .await
            .map_err(map_sea_err)?
            .into_iter()
            .map(|(name, attributes)| {
                let edge_text = attributes
                    .as_ref()
                    .and_then(|attributes| attributes.get("edge_text"))
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_string);
                (name, edge_text)
            })
            .collect(),
    };

    let texts: BTreeSet<String> = pairs
        .iter()
        .map(|(name, edge_text)| EdgeType::retrieval_text(edge_text.as_deref(), name))
        .collect();
    Ok(texts.into_iter().collect())
}

/// SQL for an edge row's `attributes.edge_text` when it is a JSON string, else
/// `NULL` — the value `attributes.get("edge_text").and_then(Value::as_str)`
/// reads. `None` for a backend without JSON functions.
///
/// SQLite guards with `json_valid` because its JSON functions raise on a
/// malformed document instead of returning `NULL`. Postgres casts to `json`
/// so a `jsonb` column (a database first written by another tool) reads the
/// same way.
fn edge_text_sql(backend: DbBackend) -> Option<&'static str> {
    match backend {
        DbBackend::Sqlite => Some(
            "CASE WHEN json_valid(attributes) THEN \
             CASE WHEN json_type(attributes, '$.edge_text') = 'text' \
             THEN json_extract(attributes, '$.edge_text') END END",
        ),
        DbBackend::Postgres => Some(
            "CASE WHEN json_typeof(CAST(attributes AS json) -> 'edge_text') = 'string' \
             THEN CAST(attributes AS json) ->> 'edge_text' END",
        ),
        _ => None,
    }
}

/// Delete the provenance node rows within `scope`, returning how many went.
///
/// The plain selection predicate, with no exclusivity check: the ownership row
/// belongs to this run whether or not the artifact it names survives.
#[instrument(
    name = "cognee.db.relational.graph_storage.delete_nodes_for_run",
    level = "info",
    skip_all,
    fields(
        cognee.db.system = tracing::field::Empty,
        cognee.db.row_count = tracing::field::Empty,
    ),
    err,
)]
pub async fn delete_nodes_for_run(
    db: &DatabaseConnection,
    scope: &RunScope<'_>,
) -> Result<u64, DatabaseError> {
    Span::current().record(COGNEE_DB_SYSTEM, database_system_label(db));
    if scope.selects_nothing() {
        Span::current().record(COGNEE_DB_ROW_COUNT, 0i64);
        return Ok(0);
    }
    let deleted = node::Entity::delete_many()
        .filter(node_selection(scope))
        .exec(db)
        .await
        .map_err(map_sea_err)?
        .rows_affected;
    Span::current().record(COGNEE_DB_ROW_COUNT, deleted as i64);
    Ok(deleted)
}

/// Delete the provenance edge rows within `scope`, returning how many went;
/// see [`delete_nodes_for_run`].
#[instrument(
    name = "cognee.db.relational.graph_storage.delete_edges_for_run",
    level = "info",
    skip_all,
    fields(
        cognee.db.system = tracing::field::Empty,
        cognee.db.row_count = tracing::field::Empty,
    ),
    err,
)]
pub async fn delete_edges_for_run(
    db: &DatabaseConnection,
    scope: &RunScope<'_>,
) -> Result<u64, DatabaseError> {
    Span::current().record(COGNEE_DB_SYSTEM, database_system_label(db));
    if scope.selects_nothing() {
        Span::current().record(COGNEE_DB_ROW_COUNT, 0i64);
        return Ok(0);
    }
    let deleted = edge::Entity::delete_many()
        .filter(edge_selection(scope))
        .exec(db)
        .await
        .map_err(map_sea_err)?
        .rows_affected;
    Span::current().record(COGNEE_DB_ROW_COUNT, deleted as i64);
    Ok(deleted)
}

/// Ids per `IN (…)` list of a retag. Each statement binds the list once plus
/// three scalars, far below SQLite's and Postgres' bound-variable caps.
const RETAG_BATCH: usize = 500;

/// Move the ledger rows run `from` wrote in `dataset_id` to run `to`: every
/// row, or only the rows naming one of `data_ids`. Returns the rows moved.
///
/// The building block of a sweep that keeps some of a run's data items
/// (SDK-1694 O5b): the kept items' rows are moved aside under a holding run
/// id, the run is swept whole — so the moved rows are claimants *outside* the
/// run and keep every artifact they name — and the rows are moved back. A
/// whole-run sweep binds no id list, so the number of kept or swept items is
/// unbounded; only this update binds them, [`RETAG_BATCH`] at a time, which
/// is exact because moving a row is the same whichever batch moves it.
#[instrument(
    name = "cognee.db.relational.graph_storage.retag_run_rows",
    level = "info",
    skip_all,
    fields(
        cognee.db.system = tracing::field::Empty,
        cognee.db.row_count = tracing::field::Empty,
    ),
    err,
)]
pub async fn retag_run_rows(
    db: &DatabaseConnection,
    from: Uuid,
    dataset_id: Uuid,
    data_ids: Option<&[Uuid]>,
    to: Uuid,
) -> Result<u64, DatabaseError> {
    Span::current().record(COGNEE_DB_SYSTEM, database_system_label(db));
    let (from_hex, to_hex, dataset_hex) = (
        uuid_hex::to_hex(from),
        uuid_hex::to_hex(to),
        uuid_hex::to_hex(dataset_id),
    );
    let batches: Vec<Option<Vec<String>>> = match data_ids {
        None => vec![None],
        Some(ids) => ids
            .chunks(RETAG_BATCH)
            .map(|batch| Some(batch.iter().copied().map(uuid_hex::to_hex).collect()))
            .collect(),
    };
    let mut moved = 0;
    for batch in batches {
        let mut nodes = Condition::all()
            .add(node::Column::PipelineRunId.eq(from_hex.clone()))
            .add(node::Column::DatasetId.eq(dataset_hex.clone()));
        let mut edges = Condition::all()
            .add(edge::Column::PipelineRunId.eq(from_hex.clone()))
            .add(edge::Column::DatasetId.eq(dataset_hex.clone()));
        if let Some(hexes) = batch {
            nodes = nodes.add(node::Column::DataId.is_in(hexes.clone()));
            edges = edges.add(edge::Column::DataId.is_in(hexes));
        }
        moved += node::Entity::update_many()
            .col_expr(node::Column::PipelineRunId, Expr::value(to_hex.clone()))
            .filter(nodes)
            .exec(db)
            .await
            .map_err(map_sea_err)?
            .rows_affected;
        moved += edge::Entity::update_many()
            .col_expr(edge::Column::PipelineRunId, Expr::value(to_hex.clone()))
            .filter(edges)
            .exec(db)
            .await
            .map_err(map_sea_err)?
            .rows_affected;
    }
    Span::current().record(COGNEE_DB_ROW_COUNT, moved as i64);
    Ok(moved)
}

/// Move run `from`'s nil-`data_id` rows in `dataset_id` that a non-nil row of
/// the same artifact still stands beside — a row of another run, a `NULL`
/// run, or one already moved to `to` — to run `to`. Returns the rows moved.
///
/// The nil row was the guard the data-scoped delete read for an EntityType, a
/// structural edge or an ontology-first entity (SDK-1694 O5a; since O6 only a
/// run-level artifact, or one a database written before then holds, has
/// one, and it is still a claim). A sweep that
/// keeps some documents keeps it while a kept or outside document still
/// produces the artifact, and takes it otherwise: a nil row nothing else
/// stands beside (a DLT schema node, a type only swept documents declared)
/// goes with the run, as Python's rollback deletes every row of the run but
/// the kept items'. Nodes match on the slug, edges on (source, target,
/// relationship). The sibling is looked for in this dataset only, like the
/// guard it is. No id list is bound.
#[instrument(
    name = "cognee.db.relational.graph_storage.retag_guarded_nil_rows",
    level = "info",
    skip_all,
    fields(
        cognee.db.system = tracing::field::Empty,
        cognee.db.row_count = tracing::field::Empty,
    ),
    err,
)]
pub async fn retag_guarded_nil_rows(
    db: &DatabaseConnection,
    from: Uuid,
    dataset_id: Uuid,
    to: Uuid,
) -> Result<u64, DatabaseError> {
    Span::current().record(COGNEE_DB_SYSTEM, database_system_label(db));
    let (from_hex, to_hex, dataset_hex, nil) = (
        uuid_hex::to_hex(from),
        uuid_hex::to_hex(to),
        uuid_hex::to_hex(dataset_id),
        uuid_hex::to_hex(Uuid::nil()),
    );
    let guarded = |ledger: Ledger| {
        let outer = ledger.table();
        let same_artifact = same_artifact(ledger, "standing", outer);
        // `IS NULL` is not redundant with `<> :run`; see `get_unique_nodes_for_run`.
        let standing = Query::select()
            .expr(Expr::val(1))
            .from_as(Alias::new(outer), Alias::new("standing"))
            .cond_where(
                same_artifact
                    .add(ledger_col("standing", "dataset_id").eq(dataset_hex.clone()))
                    .add(ledger_col("standing", "data_id").ne(nil.clone()))
                    .add(
                        Condition::any()
                            .add(ledger_col("standing", "pipeline_run_id").is_null())
                            .add(ledger_col("standing", "pipeline_run_id").ne(from_hex.clone())),
                    ),
            )
            .to_owned();
        Condition::all()
            .add(ledger_col(outer, "pipeline_run_id").eq(from_hex.clone()))
            .add(ledger_col(outer, "dataset_id").eq(dataset_hex.clone()))
            .add(ledger_col(outer, "data_id").eq(nil.clone()))
            .add(Expr::exists(standing))
    };
    let mut moved = node::Entity::update_many()
        .col_expr(node::Column::PipelineRunId, Expr::value(to_hex.clone()))
        .filter(guarded(Ledger::Nodes))
        .exec(db)
        .await
        .map_err(map_sea_err)?
        .rows_affected;
    moved += edge::Entity::update_many()
        .col_expr(edge::Column::PipelineRunId, Expr::value(to_hex))
        .filter(guarded(Ledger::Edges))
        .exec(db)
        .await
        .map_err(map_sea_err)?
        .rows_affected;
    Span::current().record(COGNEE_DB_ROW_COUNT, moved as i64);
    Ok(moved)
}

/// The distinct data items the run touched within `scope` — the set whose
/// completion markers a sweep has to clear.
///
/// Read *before* the ownership rows go: they are what carries the answer.
/// A `SELECT DISTINCT` rather than a load of every selected row (which is what
/// Python's `rollback.py` does): a large run owns millions of rows, while the
/// distinct data ids are bounded by the files in the dataset.
///
/// Exclusivity is deliberately *not* applied. A data item whose every artifact
/// is also claimed elsewhere still had its work rolled back, so its marker must
/// go even though none of its artifacts do.
///
/// A row whose stored id will not parse is skipped with a warning rather than
/// failing the call: this feeds an error-path operation that has to make
/// progress on everything else.
#[instrument(
    name = "cognee.db.relational.graph_storage.get_data_ids_for_run",
    level = "info",
    skip_all,
    fields(
        cognee.db.system = tracing::field::Empty,
        cognee.db.row_count = tracing::field::Empty,
    ),
    err,
)]
pub async fn get_data_ids_for_run(
    db: &DatabaseConnection,
    scope: &RunScope<'_>,
) -> Result<Vec<Uuid>, DatabaseError> {
    Span::current().record(COGNEE_DB_SYSTEM, database_system_label(db));
    if scope.selects_nothing() {
        Span::current().record(COGNEE_DB_ROW_COUNT, 0i64);
        return Ok(Vec::new());
    }

    // Two queries folded together in Rust rather than a SQL `UNION`: this
    // reuses `node_selection` / `edge_selection` verbatim, so the set of data
    // items reported can never drift from the set of rows deleted.
    let node_hexes: Vec<String> = node::Entity::find()
        .select_only()
        .column(node::Column::DataId)
        .distinct()
        .filter(node_selection(scope))
        .into_tuple::<String>()
        .all(db)
        .await
        .map_err(map_sea_err)?;

    let edge_hexes: Vec<String> = edge::Entity::find()
        .select_only()
        .column(edge::Column::DataId)
        .distinct()
        .filter(edge_selection(scope))
        .into_tuple::<String>()
        .all(db)
        .await
        .map_err(map_sea_err)?;

    // BTreeSet, not HashSet: a deterministic order keeps the sweep's marker
    // clearing (and its tests) reproducible.
    let mut data_ids = BTreeSet::new();
    for hex in node_hexes.into_iter().chain(edge_hexes) {
        match uuid_hex::from_hex(&hex) {
            // A nil row names no data item, so there is no marker to clear.
            Ok(id) if id.is_nil() => {}
            Ok(id) => {
                data_ids.insert(id);
            }
            Err(e) => warn!("Skipping unparseable provenance data_id {hex:?}: {e}"),
        }
    }

    Span::current().record(COGNEE_DB_ROW_COUNT, data_ids.len() as i64);
    Ok(data_ids.into_iter().collect())
}

#[cfg(test)]
#[allow(
    clippy::expect_used,
    reason = "test code — panics are acceptable failures"
)]
mod tests {
    use super::{
        LIKE_ESCAPE, SQL_PRE_FOLDS, UNICODE_WHITE_SPACE, claim_like_pattern, is_claim_literal,
    };
    use cognee_models::EdgeType;
    use cognee_utils::id_generation::normalize_identifier;

    fn all_chars() -> impl Iterator<Item = char> {
        (0..=u32::from(char::MAX)).filter_map(char::from_u32)
    }

    /// Rust model of `claim_fold_sql` on SQLite (`lower` folds ASCII only).
    fn sqlite_fold(text: &str) -> String {
        let mut folded = text.trim().to_string();
        for (from, to) in SQL_PRE_FOLDS {
            folded = folded.replace(from, to);
        }
        folded
            .to_ascii_lowercase()
            .replace(' ', "_")
            .replace('\'', "")
    }

    /// `value LIKE pattern ESCAPE '!'`.
    fn like(value: &str, pattern: &str) -> bool {
        #[derive(Clone, Copy)]
        enum Token {
            Lit(char),
            One,
            Any,
        }
        let mut tokens = Vec::new();
        let mut chars = pattern.chars();
        while let Some(c) = chars.next() {
            tokens.push(match c {
                LIKE_ESCAPE => Token::Lit(chars.next().expect("escape is followed")),
                '_' => Token::One,
                '%' => Token::Any,
                c => Token::Lit(c),
            });
        }
        let value: Vec<char> = value.chars().collect();
        // matches[i][j]: tokens[i..] match value[j..].
        let mut matches = vec![vec![false; value.len() + 1]; tokens.len() + 1];
        matches[tokens.len()][value.len()] = true;
        for i in (0..tokens.len()).rev() {
            for j in (0..=value.len()).rev() {
                matches[i][j] = match tokens[i] {
                    Token::Any => matches[i + 1][j] || (j < value.len() && matches[i][j + 1]),
                    Token::One => j < value.len() && matches[i + 1][j + 1],
                    Token::Lit(c) => j < value.len() && value[j] == c && matches[i + 1][j + 1],
                };
            }
        }
        matches[0][0]
    }

    /// Whether the claim prefilter selects a row with `row_text` when a
    /// candidate is `candidate`: on the `IN` path for a key made of literal
    /// characters, on the `LIKE` path otherwise.
    fn prefilter_selects(row_text: &str, candidate: &str) -> bool {
        let key = normalize_identifier(&EdgeType::retrieval_text(Some(candidate), ""));
        if key.chars().all(is_claim_literal) {
            sqlite_fold(row_text) == key
        } else {
            like(&sqlite_fold(row_text), &claim_like_pattern(&key))
        }
    }

    #[test]
    fn claim_patterns_collapse_wildcard_runs() {
        assert_eq!(claim_like_pattern("über_straße"), "%ber!_stra%e");
        assert_eq!(claim_like_pattern("жук"), "%");
        assert_eq!(claim_like_pattern("100%_sure!"), "100!%!_sure!!");
        assert!(like("Über_x", "%ber!_x"));
        assert!(!like("Über_y", "%ber!_x"));
    }

    /// Every non-ASCII character whose lowercase holds an ASCII one, or is
    /// longer than one character, is folded in SQL first: the ASCII lowering
    /// that follows would leave it as it is.
    #[test]
    fn only_listed_non_ascii_chars_lowercase_to_ascii() {
        for c in all_chars().filter(|c| !c.is_ascii()) {
            let lower: String = c.to_lowercase().collect();
            let listed = SQL_PRE_FOLDS
                .iter()
                .find(|(from, _)| from.chars().eq([c]))
                .map(|(_, to)| *to);
            if lower.chars().any(|l| l.is_ascii()) || lower.chars().count() > 1 {
                assert_eq!(listed, Some(lower.as_str()), "U+{:04X}", u32::from(c));
            } else {
                assert_eq!(listed, None, "U+{:04X} needs no pre-fold", u32::from(c));
            }
        }
    }

    /// A pattern keeps a point-key character literal only when no other
    /// stored character lowercases to it, so the prefilter never drops a row
    /// whose text maps to the candidate's point.
    #[test]
    fn only_uncased_chars_are_literal_in_claim_patterns() {
        for c in all_chars().filter(|c| !c.is_ascii()) {
            if SQL_PRE_FOLDS.iter().any(|(from, _)| from.chars().eq([c])) {
                continue;
            }
            let mut lower = c.to_lowercase();
            let l = lower.next().expect("a lowercase is never empty");
            assert!(lower.next().is_none(), "U+{:04X}", u32::from(c));
            if l != c {
                assert!(
                    !is_claim_literal(l),
                    "U+{:04X} lowercases to literal U+{:04X}",
                    u32::from(c),
                    u32::from(l)
                );
            }
        }
    }

    /// Exhaustive: a row whose text differs from the candidate only by any one
    /// character's case is selected by the prefilter (SDK-2001).
    #[test]
    fn prefilter_selects_every_case_variant_of_one_character() {
        for c in all_chars() {
            let row = format!(" Works {c}'s at ");
            let candidate = row.to_lowercase();
            assert_eq!(
                EdgeType::point_id_for(Some(&row), ""),
                EdgeType::point_id_for(Some(&candidate), ""),
            );
            assert!(
                prefilter_selects(&row, &candidate),
                "U+{:04X}: {row:?} vs {candidate:?}",
                u32::from(c)
            );
            if row.trim().is_empty() {
                continue;
            }
            let upper = row.to_uppercase();
            if EdgeType::point_id_for(Some(&upper), "") == EdgeType::point_id_for(Some(&row), "") {
                assert!(prefilter_selects(&upper, &row), "U+{:04X}", u32::from(c));
            }
        }
    }

    #[test]
    fn prefilter_matches_spacing_apostrophes_and_wildcard_characters_exactly() {
        assert!(prefilter_selects("works at", "works_at"));
        assert!(prefilter_selects("Works_At", "works at"));
        assert!(prefilter_selects("ALICE'S UNCLE", "alices uncle"));
        assert!(prefilter_selects("\u{212A}elvin", "kelvin"));
        assert!(prefilter_selects("\u{130}stanbul", "i\u{307}stanbul"));
        assert!(prefilter_selects("ÜBER Straße", "über straße"));
        assert!(prefilter_selects("100% sure!", "100% SURE!"));
        // `%`, `_` and the escape match only themselves.
        assert!(!prefilter_selects("100x sure!", "100% sure!"));
        assert!(!prefilter_selects("works-at", "works_at"));
        assert!(!prefilter_selects("works at!", "works at?"));
        assert!(!prefilter_selects("works at", "works at acme"));
    }

    /// The SQL trim set is exactly what `str::trim` strips, so the candidate
    /// filter matches a row iff `EdgeType::retrieval_text` would.
    #[test]
    fn sql_trim_set_is_rusts_whitespace() {
        let expected: String = (0..=u32::from(char::MAX))
            .filter_map(char::from_u32)
            .filter(|c| c.is_whitespace())
            .collect();
        assert_eq!(UNICODE_WHITE_SPACE, expected);
    }
}
