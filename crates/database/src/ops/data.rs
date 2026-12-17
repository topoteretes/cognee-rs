use std::collections::BTreeSet;

use chrono::{DateTime, SubsecRound, Utc};
use cognee_models::{Data, Dataset};
use cognee_utils::tracing_keys::{COGNEE_DB_ROW_COUNT, COGNEE_DB_SYSTEM};
use sea_orm::{
    ActiveModelTrait, ActiveValue::Set, ColumnTrait, Condition, DatabaseConnection, EntityTrait,
    PaginatorTrait, QueryFilter, QueryOrder, QuerySelect, sea_query::Expr,
};
use tracing::{Span, instrument, warn};
use uuid::Uuid;

use crate::conversions::map_sea_err;
use crate::database_system_label;
use crate::entities::{data, dataset};
use crate::types::DatabaseError;
use crate::uuid_hex;

#[instrument(
    name = "cognee.db.relational.data.create_data",
    level = "info",
    skip_all,
    fields(cognee.db.system = tracing::field::Empty),
    err,
)]
pub async fn create_data(db: &DatabaseConnection, d: Data) -> Result<Data, DatabaseError> {
    Span::current().record(COGNEE_DB_SYSTEM, database_system_label(db));
    data::ActiveModel::from(&d)
        .insert(db)
        .await
        .map_err(map_sea_err)?;
    Ok(d)
}

#[instrument(
    name = "cognee.db.relational.data.get_data",
    level = "info",
    skip_all,
    fields(
        cognee.db.system = tracing::field::Empty,
        cognee.db.row_count = tracing::field::Empty,
    ),
    err,
)]
pub async fn get_data(db: &DatabaseConnection, id: Uuid) -> Result<Option<Data>, DatabaseError> {
    Span::current().record(COGNEE_DB_SYSTEM, database_system_label(db));
    let result = data::Entity::find_by_id(uuid_hex::to_hex(id))
        .one(db)
        .await
        .map_err(map_sea_err)
        .map(|opt| opt.map(Data::from))?;
    Span::current().record(
        COGNEE_DB_ROW_COUNT,
        if result.is_some() { 1i64 } else { 0i64 },
    );
    Ok(result)
}

/// Resolve a caller-supplied data id to the canonical row id in a dataset —
/// Python's `resolve_data_id` (`cognee/modules/data/methods/resolve_data_id.py`).
///
/// Users hold data ids in external mappings, so every id ever issued keeps
/// resolving: the exact id wins (the normal case: ids survive updates and the
/// dataset-scoping backfill); on a miss the id is matched against `legacy_id`,
/// the recorded original of a row whose identity forked when a pre-scoping
/// shared row was split per dataset. Both lookups are dataset-scoped, not
/// owner-scoped. Returns `None` when the id is unknown in `dataset_id`.
#[instrument(
    name = "cognee.db.relational.data.resolve_data_id",
    level = "info",
    skip_all,
    fields(cognee.db.system = tracing::field::Empty),
    err,
)]
pub async fn resolve_data_id(
    db: &DatabaseConnection,
    dataset_id: Uuid,
    data_id: Uuid,
) -> Result<Option<Uuid>, DatabaseError> {
    Span::current().record(COGNEE_DB_SYSTEM, database_system_label(db));
    let dataset_hex = uuid_hex::to_hex(dataset_id);
    let exact = data::Entity::find()
        .filter(data::Column::Id.eq(uuid_hex::to_hex(data_id)))
        .filter(data::Column::DatasetId.eq(dataset_hex.clone()))
        .one(db)
        .await
        .map_err(map_sea_err)?;
    if let Some(row) = exact {
        return Ok(Some(Data::from(row).id));
    }
    let legacy = data::Entity::find()
        .filter(data::Column::LegacyId.eq(uuid_hex::to_hex(data_id)))
        .filter(data::Column::DatasetId.eq(dataset_hex))
        .order_by_asc(data::Column::CreatedAt)
        .order_by_asc(data::Column::Id)
        .one(db)
        .await
        .map_err(map_sea_err)?;
    Ok(legacy.map(|row| Data::from(row).id))
}

/// The row holding `content_hash` in `dataset_id` for `owner_id` and
/// `tenant_id`, if any — Python's `identify` / `identify_many`
/// (`cognee/modules/ingestion/identify_many.py`): dedup is a lookup scoped to
/// `(dataset, owner, tenant)`, with strict tenant equality (`None` matches only
/// a tenant-less row). When duplicates exist the oldest row wins.
#[instrument(
    name = "cognee.db.relational.data.find_data_in_dataset",
    level = "info",
    skip_all,
    fields(
        cognee.db.system = tracing::field::Empty,
        cognee.db.row_count = tracing::field::Empty,
    ),
    err,
)]
pub async fn find_data_in_dataset(
    db: &DatabaseConnection,
    dataset_id: Uuid,
    content_hash: &str,
    owner_id: Uuid,
    tenant_id: Option<Uuid>,
) -> Result<Option<Data>, DatabaseError> {
    Span::current().record(COGNEE_DB_SYSTEM, database_system_label(db));
    let tenant_filter = match tenant_id {
        Some(tenant_id) => data::Column::TenantId.eq(uuid_hex::to_hex(tenant_id)),
        None => data::Column::TenantId.is_null(),
    };
    let result = data::Entity::find()
        .filter(data::Column::DatasetId.eq(uuid_hex::to_hex(dataset_id)))
        .filter(data::Column::ContentHash.eq(content_hash))
        .filter(data::Column::OwnerId.eq(uuid_hex::to_hex(owner_id)))
        .filter(tenant_filter)
        .order_by_asc(data::Column::CreatedAt)
        .order_by_asc(data::Column::Id)
        .one(db)
        .await
        .map_err(map_sea_err)?
        .map(Data::from);
    Span::current().record(
        COGNEE_DB_ROW_COUNT,
        if result.is_some() { 1i64 } else { 0i64 },
    );
    Ok(result)
}

/// How many `Data` rows reference `location` as their `raw_data_location` or
/// `original_data_location`.
///
/// Stored files are content-addressed (`text_<content_hash>.txt`), so the
/// dataset-scoped rows of the same content in several datasets share one
/// file. The delete path removes a file only once no row references it —
/// Python's `remove_data_file_if_unreferenced`
/// (`SqlAlchemyAdapter.py`, `delete_data_entity`).
#[instrument(
    name = "cognee.db.relational.data.count_data_location_references",
    level = "info",
    skip_all,
    fields(
        cognee.db.system = tracing::field::Empty,
        cognee.db.row_count = tracing::field::Empty,
    ),
    err,
)]
pub async fn count_data_location_references(
    db: &DatabaseConnection,
    location: &str,
) -> Result<usize, DatabaseError> {
    Span::current().record(COGNEE_DB_SYSTEM, database_system_label(db));
    let count: u64 = data::Entity::find()
        .filter(
            Condition::any()
                .add(data::Column::RawDataLocation.eq(location))
                .add(data::Column::OriginalDataLocation.eq(location)),
        )
        .count(db)
        .await
        .map_err(map_sea_err)?;
    Span::current().record(COGNEE_DB_ROW_COUNT, count as i64);
    Ok(count as usize)
}

/// Whether `system_metadata` is a code-repository route stamp
/// (`source == "code_repo"`) whose `repo_path` is exactly `repo_path`.
pub fn is_code_repo_stamp_for(system_metadata: Option<&str>, repo_path: &str) -> bool {
    let Some(text) = system_metadata else {
        return false;
    };
    let Ok(serde_json::Value::Object(stamp)) = serde_json::from_str::<serde_json::Value>(text)
    else {
        return false;
    };
    stamp.get("source").and_then(serde_json::Value::as_str)
        == Some(cognee_models::code_repo::SOURCE_CODE_REPO)
        && stamp.get("repo_path").and_then(serde_json::Value::as_str) == Some(repo_path)
}

/// The `dataset_id` of every `Data` row whose `system_metadata` is a
/// code-repository stamp naming exactly `repo_path` (one entry per row,
/// `None` for a detached row). The delete path removes a cognee clone, or a
/// dataset's `.enola-<dataset_id>` snapshot in a repository, only once no
/// row references it any more.
///
/// A `LIKE` on the stamp's `source` value narrows the scan in SQL (the
/// column is JSON text on both SQLite and Postgres); the exact `source` and
/// `repo_path` comparison is done on the parsed JSON.
#[instrument(
    name = "cognee.db.relational.data.list_code_repo_path_references",
    level = "info",
    skip_all,
    fields(
        cognee.db.system = tracing::field::Empty,
        cognee.db.row_count = tracing::field::Empty,
    ),
    err,
)]
pub async fn list_code_repo_path_references(
    db: &DatabaseConnection,
    repo_path: &str,
) -> Result<Vec<Option<Uuid>>, DatabaseError> {
    Span::current().record(COGNEE_DB_SYSTEM, database_system_label(db));
    let rows: Vec<(Option<String>, Option<String>)> = data::Entity::find()
        .select_only()
        .column(data::Column::DatasetId)
        .column(data::Column::SystemMetadata)
        .filter(
            data::Column::SystemMetadata
                .like(format!("%{}%", cognee_models::code_repo::SOURCE_CODE_REPO)),
        )
        .into_tuple()
        .all(db)
        .await
        .map_err(map_sea_err)?;
    let mut references = Vec::new();
    for (dataset_id, system_metadata) in rows {
        if is_code_repo_stamp_for(system_metadata.as_deref(), repo_path) {
            references.push(
                uuid_hex::from_hex_opt(dataset_id.as_deref()).map_err(|error| {
                    DatabaseError::QueryError(format!("invalid data.dataset_id: {error}"))
                })?,
            );
        }
    }
    Span::current().record(COGNEE_DB_ROW_COUNT, references.len() as i64);
    Ok(references)
}

#[instrument(
    name = "cognee.db.relational.data.delete_data",
    level = "info",
    skip_all,
    fields(cognee.db.system = tracing::field::Empty),
    err,
)]
pub async fn delete_data(db: &DatabaseConnection, id: Uuid) -> Result<(), DatabaseError> {
    Span::current().record(COGNEE_DB_SYSTEM, database_system_label(db));
    data::Entity::delete_by_id(uuid_hex::to_hex(id))
        .exec(db)
        .await
        .map_err(map_sea_err)?;
    // The evidence sidecar has no foreign key to `data`, so its rows are swept
    // here, after the row is gone (Python `delete_data_entity` →
    // `delete_edge_evidence`). A sidecar failure never fails the delete:
    // lookups already skip evidence whose `Data` row no longer exists.
    if let Err(error) = super::edge_evidence::delete_edge_evidence_for_data(db, id).await {
        tracing::warn!(data_id = %id, %error, "unable to remove edge evidence of a deleted data row");
    }
    Ok(())
}

/// Write the whole row `d` (matched by `d.id`) and stamp `updated_at`.
///
/// Every column is written from `d`, including the ones other writers own
/// (`pipeline_status`, `token_count`, `last_accessed`), so a write from a
/// snapshot rolls back whatever a concurrent cognify or search wrote to the
/// row since the snapshot was read. Not for a row a pipeline may be working
/// on: the ingest pipeline uses the targeted [`refresh_pinned_data_row`],
/// [`refresh_data_row`] and [`update_data_node_set`] instead.
#[instrument(
    name = "cognee.db.relational.data.update_data",
    level = "info",
    skip_all,
    fields(cognee.db.system = tracing::field::Empty),
    err,
)]
pub async fn update_data(db: &DatabaseConnection, d: Data) -> Result<Data, DatabaseError> {
    Span::current().record(COGNEE_DB_SYSTEM, database_system_label(db));
    let mut model = data::ActiveModel::from(&d);
    model.updated_at = Set(Some(Utc::now()));
    model.update(db).await.map_err(map_sea_err)?;
    Ok(d)
}

/// Write the columns a pinned re-add describes from `row` (matched by
/// `row.id`), stamping `updated_at`: the ingest pipeline's in-place refresh
/// of a pinned row (`update()`, a re-added code repository).
///
/// Written: `name`, both locations, `extension`, `mime_type`, the original
/// extension and MIME type, `loader_engine`, `owner_id`, `tenant_id`, both
/// content hashes, `data_size`, `external_metadata`, `node_set`,
/// `system_metadata`, `label` and `importance_weight`. Left as they are: the
/// row's identity (`id`, `dataset_id`, `legacy_id`, `created_at`) and the
/// columns other writers own — `token_count` (cognify), `last_accessed`
/// (search) and `pipeline_status` (the completion markers). A whole-row write
/// from the snapshot the pipeline read would roll back whatever a concurrent
/// cognify or search wrote to those in between: the add holds no dataset lock
/// while it writes the row, and the lock is in-process anyway.
///
/// `clear_pipeline_status` (the content changed) sets `pipeline_status` to
/// `NULL` in the same statement, so the next cognify redoes the row. That is
/// a reset, not a read-modify-write: a marker written before it is meant to
/// go.
///
/// Several written columns are merged from the row the caller read (the
/// metadata and node set are a PATCH, an absent label or weight keeps the
/// stored one, the content hash decides the reset). So the write is a
/// compare-and-swap on `expected`, that read: it lands only while the row
/// still holds every column of [`DataRowSnapshot`] as read, and otherwise
/// returns [`RowRefresh::Stale`] for the caller to re-read and re-merge. A
/// concurrent re-add of the same row (an unpinned add of the same content
/// takes another in-process lock, and another process takes none) therefore
/// cannot have its write lost under one merged from an older read.
///
/// Returns the `updated_at` written, truncated to microseconds so it equals
/// what a later read returns. A missing row is [`DatabaseError::NotFound`].
#[instrument(
    name = "cognee.db.relational.data.refresh_pinned_data_row",
    level = "info",
    skip_all,
    fields(cognee.db.system = tracing::field::Empty),
    err,
)]
pub async fn refresh_pinned_data_row(
    db: &DatabaseConnection,
    row: &Data,
    expected: &DataRowSnapshot,
    clear_pipeline_status: bool,
) -> Result<RowRefresh, DatabaseError> {
    Span::current().record(COGNEE_DB_SYSTEM, database_system_label(db));
    let updated_at = Utc::now().trunc_subsecs(6);
    let mut update = data::Entity::update_many()
        .col_expr(data::Column::Name, Expr::value(row.name.clone()))
        .col_expr(
            data::Column::RawDataLocation,
            Expr::value(row.raw_data_location.clone()),
        )
        .col_expr(
            data::Column::OriginalDataLocation,
            Expr::value(row.original_data_location.clone()),
        )
        .col_expr(data::Column::Extension, Expr::value(row.extension.clone()))
        .col_expr(data::Column::MimeType, Expr::value(row.mime_type.clone()))
        .col_expr(
            data::Column::OriginalExtension,
            Expr::value(row.original_extension.clone()),
        )
        .col_expr(
            data::Column::OriginalMimeType,
            Expr::value(row.original_mime_type.clone()),
        )
        .col_expr(
            data::Column::LoaderEngine,
            Expr::value(row.loader_engine.clone()),
        )
        .col_expr(
            data::Column::OwnerId,
            Expr::value(uuid_hex::to_hex(row.owner_id)),
        )
        .col_expr(
            data::Column::TenantId,
            Expr::value(uuid_hex::to_hex_opt(row.tenant_id)),
        )
        .col_expr(
            data::Column::ContentHash,
            Expr::value(row.content_hash.clone()),
        )
        .col_expr(
            data::Column::RawContentHash,
            Expr::value(row.raw_content_hash.clone()),
        )
        .col_expr(data::Column::DataSize, Expr::value(row.data_size))
        .col_expr(
            data::Column::ExternalMetadata,
            Expr::value(row.external_metadata.clone()),
        )
        .col_expr(data::Column::NodeSet, Expr::value(row.node_set.clone()))
        .col_expr(
            data::Column::SystemMetadata,
            Expr::value(row.system_metadata.clone()),
        )
        .col_expr(data::Column::Label, Expr::value(row.label.clone()))
        .col_expr(
            data::Column::ImportanceWeight,
            Expr::value(row.importance_weight),
        )
        .col_expr(data::Column::UpdatedAt, Expr::value(Some(updated_at)));
    if clear_pipeline_status {
        update = update.col_expr(data::Column::PipelineStatus, Expr::value(None::<String>));
    }
    let id = uuid_hex::to_hex(row.id);
    let result = update
        .filter(data::Column::Id.eq(id.clone()))
        .filter(expected.unchanged())
        .exec(db)
        .await
        .map_err(map_sea_err)?;
    refresh_outcome(db, &id, row.id, result.rows_affected, updated_at).await
}

/// The columns of a `Data` row that a re-add's refresh merges into what it
/// writes, as the refresh read them: the guard of [`refresh_data_row`] and
/// [`refresh_pinned_data_row`].
///
/// A re-add reads the row, merges the item into it (the metadata and node set
/// are a PATCH; an absent label, weight or route stamp keeps the stored one;
/// the content hash decides whether the content changed; the locations decide
/// which files the row lets go of; the owner and tenant are the dedup scope
/// the row was found in, which a pinned re-add by another user moves) and
/// writes the result. Two re-adds of one
/// row that interleave read-read-write-write would lose the first write under
/// the second, merged from the older read. The refresh therefore applies only
/// while the row still holds these values (`IS NULL` for an absent one), in
/// the same `UPDATE`, which is atomic on both backends: SQLite runs it under
/// its writer lock, and Postgres re-checks the `WHERE` on the newest row
/// version after waiting on a concurrent writer (READ COMMITTED). A refresh
/// that misses returns [`RowRefresh::Stale`]; the caller re-reads and
/// re-merges, like [`swap_pipeline_status`].
///
/// The columns other writers own (`pipeline_status`, `token_count`,
/// `last_accessed`) are not in the guard: the refresh does not write them
/// from its read (a content change resets `pipeline_status` outright), so a
/// marker or access written in between neither blocks it nor is lost.
#[derive(Debug, Clone, PartialEq)]
pub struct DataRowSnapshot {
    pub content_hash: String,
    pub raw_data_location: String,
    pub original_data_location: String,
    pub external_metadata: Option<String>,
    pub node_set: Option<String>,
    pub system_metadata: Option<String>,
    pub label: Option<String>,
    pub importance_weight: Option<f64>,
    pub owner_id: Uuid,
    pub tenant_id: Option<Uuid>,
}

impl From<&Data> for DataRowSnapshot {
    fn from(row: &Data) -> Self {
        Self {
            content_hash: row.content_hash.clone(),
            raw_data_location: row.raw_data_location.clone(),
            original_data_location: row.original_data_location.clone(),
            external_metadata: row.external_metadata.clone(),
            node_set: row.node_set.clone(),
            system_metadata: row.system_metadata.clone(),
            label: row.label.clone(),
            importance_weight: row.importance_weight,
            owner_id: row.owner_id,
            tenant_id: row.tenant_id,
        }
    }
}

impl DataRowSnapshot {
    /// The `WHERE` that holds while the row still has these values. The
    /// weight is compared exactly: it is the stored `f64` read back, which
    /// both backends return bit for bit.
    fn unchanged(&self) -> Condition {
        fn text_eq(column: data::Column, value: &Option<String>) -> Condition {
            Condition::all().add(match value {
                Some(value) => column.eq(value.clone()),
                None => column.is_null(),
            })
        }
        Condition::all()
            .add(data::Column::ContentHash.eq(self.content_hash.clone()))
            .add(data::Column::RawDataLocation.eq(self.raw_data_location.clone()))
            .add(data::Column::OriginalDataLocation.eq(self.original_data_location.clone()))
            .add(text_eq(
                data::Column::ExternalMetadata,
                &self.external_metadata,
            ))
            .add(text_eq(data::Column::NodeSet, &self.node_set))
            .add(text_eq(data::Column::SystemMetadata, &self.system_metadata))
            .add(text_eq(data::Column::Label, &self.label))
            .add(match self.importance_weight {
                Some(weight) => data::Column::ImportanceWeight.eq(weight),
                None => data::Column::ImportanceWeight.is_null(),
            })
            .add(data::Column::OwnerId.eq(uuid_hex::to_hex(self.owner_id)))
            .add(text_eq(
                data::Column::TenantId,
                &uuid_hex::to_hex_opt(self.tenant_id),
            ))
    }
}

/// How many times a re-add re-reads and re-merges a row whose guarded refresh
/// found it changed ([`RowRefresh::Stale`]) before giving up: the ingest
/// pipeline's bound. Only re-adds of the same row contend, and each lands
/// once, so a bound this high is reached only by a row that never stops
/// changing.
pub const DATA_ROW_REFRESH_ATTEMPTS: usize = 16;

/// What a guarded re-add refresh ([`refresh_data_row`],
/// [`refresh_pinned_data_row`]) did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowRefresh {
    /// The refresh landed; the `updated_at` it wrote, as a later read returns
    /// it.
    Written(DateTime<Utc>),
    /// The row changed since the caller's read (see [`DataRowSnapshot`]):
    /// nothing was written. Re-read the row, re-merge and retry.
    Stale,
}

/// Turn a guarded refresh's row count into its outcome: one row is
/// [`RowRefresh::Written`]; none is [`RowRefresh::Stale`] while the row
/// exists and [`DatabaseError::NotFound`] once it is gone.
async fn refresh_outcome(
    db: &DatabaseConnection,
    id: &str,
    data_id: Uuid,
    rows_affected: u64,
    updated_at: DateTime<Utc>,
) -> Result<RowRefresh, DatabaseError> {
    if rows_affected > 0 {
        return Ok(RowRefresh::Written(updated_at));
    }
    let exists = data::Entity::find_by_id(id.to_owned())
        .count(db)
        .await
        .map_err(map_sea_err)?
        > 0;
    if exists {
        Ok(RowRefresh::Stale)
    } else {
        Err(DatabaseError::NotFound(format!("Data {data_id} not found")))
    }
}

/// Update only the `node_set` and `external_metadata` columns of a Data
/// record, stamping `updated_at`.
///
/// It was the re-add refresh of the ingest pipeline (Python's `ingest_data`
/// update branch rewrites those two fields on a re-add of stored content),
/// now [`refresh_data_row`]. It is one targeted `UPDATE` rather than a full-row write from a snapshot so a
/// `token_count`, `last_accessed` or `pipeline_status` written by a concurrent
/// cognify or search between the pipeline's read and this write survives.
///
/// Returns the `updated_at` it wrote, so a caller holding the row it read
/// before can patch that snapshot instead of reading the row back: the
/// timestamp is truncated to microseconds, the finest precision every
/// supported store keeps, so the returned value equals what a later read
/// returns. (`UPDATE ... RETURNING` would serve the same purpose, but sea-orm
/// only issues it on SQLite behind its `sqlite-use-returning-for-3_35`
/// feature — which would switch every SQLite insert to RETURNING too — and
/// panics with `unimplemented!` without it.)
///
/// Returns [`DatabaseError::NotFound`] when no row has `data_id`, like
/// [`update_data_token_count`].
///
/// Unguarded: the two columns are written whatever the row holds. A caller
/// that merges what it writes from an earlier read of the row (as the ingest
/// pipeline's re-add does) uses [`refresh_data_row`], whose write is a
/// compare-and-swap on that read, so a concurrent re-add is not lost.
#[instrument(
    name = "cognee.db.relational.data.update_data_node_set",
    level = "info",
    skip_all,
    fields(cognee.db.system = tracing::field::Empty),
    err,
)]
pub async fn update_data_node_set(
    db: &DatabaseConnection,
    data_id: Uuid,
    node_set: Option<&str>,
    external_metadata: Option<&str>,
) -> Result<DateTime<Utc>, DatabaseError> {
    Span::current().record(COGNEE_DB_SYSTEM, database_system_label(db));
    let updated_at = Utc::now().trunc_subsecs(6);
    let result = data::Entity::update_many()
        .col_expr(
            data::Column::NodeSet,
            Expr::value(node_set.map(str::to_owned)),
        )
        .col_expr(
            data::Column::ExternalMetadata,
            Expr::value(external_metadata.map(str::to_owned)),
        )
        .col_expr(data::Column::UpdatedAt, Expr::value(Some(updated_at)))
        .filter(data::Column::Id.eq(uuid_hex::to_hex(data_id)))
        .exec(db)
        .await
        .map_err(map_sea_err)?;

    if result.rows_affected == 0 {
        return Err(DatabaseError::NotFound(format!("Data {data_id} not found")));
    }
    Ok(updated_at)
}

/// Set only the `system_metadata` column (the cognee-owned route stamp, see
/// [`Data::system_metadata`]) of a Data record, stamping `updated_at`. `None`
/// clears it. A targeted update like [`update_data_node_set`], so concurrent
/// writes to other columns survive.
///
/// Returns the `updated_at` written; [`DatabaseError::NotFound`] when no row
/// has `data_id`.
#[instrument(
    name = "cognee.db.relational.data.update_data_system_metadata",
    level = "info",
    skip_all,
    fields(cognee.db.system = tracing::field::Empty),
    err,
)]
pub async fn update_data_system_metadata(
    db: &DatabaseConnection,
    data_id: Uuid,
    system_metadata: Option<&str>,
) -> Result<DateTime<Utc>, DatabaseError> {
    Span::current().record(COGNEE_DB_SYSTEM, database_system_label(db));
    let updated_at = Utc::now().trunc_subsecs(6);
    let result = data::Entity::update_many()
        .col_expr(
            data::Column::SystemMetadata,
            Expr::value(system_metadata.map(str::to_owned)),
        )
        .col_expr(data::Column::UpdatedAt, Expr::value(Some(updated_at)))
        .filter(data::Column::Id.eq(uuid_hex::to_hex(data_id)))
        .exec(db)
        .await
        .map_err(map_sea_err)?;

    if result.rows_affected == 0 {
        return Err(DatabaseError::NotFound(format!("Data {data_id} not found")));
    }
    Ok(updated_at)
}

/// The columns Python's `ingest_data` update branch rewrites on a re-add of
/// an existing row (`ingest_data.py` ~470-545), minus the ones the dedup
/// lookup already fixes (`content_hash`, `owner_id`, `tenant_id`,
/// `dataset_id`). `label` and `system_metadata` are only written when `Some`
/// (Python: "absent means leave unchanged").
#[derive(Debug, Clone)]
pub struct DataRowRefresh {
    pub name: String,
    pub raw_data_location: String,
    pub original_data_location: String,
    pub extension: String,
    pub mime_type: String,
    pub original_extension: Option<String>,
    pub original_mime_type: Option<String>,
    pub loader_engine: Option<String>,
    pub raw_content_hash: Option<String>,
    pub data_size: i64,
    pub label: Option<String>,
    pub node_set: Option<String>,
    pub external_metadata: Option<String>,
    /// The item's own route stamp, a patch: `Some` replaces the stored
    /// `system_metadata`, `None` leaves the column untouched. Python writes
    /// the column on a re-add only when the item carries a stamp or the
    /// content changed (`ingest_data.py:589-590`), and a dedup hit never
    /// changes the content. To clear the stamp use
    /// [`update_data_system_metadata`].
    pub system_metadata: Option<String>,
}

/// Rewrite the re-add columns of `data_id` (see [`DataRowRefresh`]) and stamp
/// `updated_at`, leaving every other column (`token_count`, `last_accessed`,
/// `pipeline_status`, ...) as it is: a targeted update, like
/// [`update_data_node_set`], so a concurrent cognify or search write survives.
///
/// The `node_set` and `external_metadata` written are merged from the row the
/// caller read, so the write is a compare-and-swap on `expected`, that read
/// (see [`DataRowSnapshot`]): a row changed since returns
/// [`RowRefresh::Stale`] and nothing is written.
///
/// Returns the `updated_at` written. A missing row is
/// [`DatabaseError::NotFound`].
#[instrument(
    name = "cognee.db.relational.data.refresh_data_row",
    level = "info",
    skip_all,
    fields(cognee.db.system = tracing::field::Empty),
    err,
)]
pub async fn refresh_data_row(
    db: &DatabaseConnection,
    data_id: Uuid,
    expected: &DataRowSnapshot,
    refresh: &DataRowRefresh,
) -> Result<RowRefresh, DatabaseError> {
    Span::current().record(COGNEE_DB_SYSTEM, database_system_label(db));
    let updated_at = Utc::now().trunc_subsecs(6);
    let mut update = data::Entity::update_many()
        .col_expr(data::Column::Name, Expr::value(refresh.name.clone()))
        .col_expr(
            data::Column::RawDataLocation,
            Expr::value(refresh.raw_data_location.clone()),
        )
        .col_expr(
            data::Column::OriginalDataLocation,
            Expr::value(refresh.original_data_location.clone()),
        )
        .col_expr(
            data::Column::Extension,
            Expr::value(refresh.extension.clone()),
        )
        .col_expr(
            data::Column::MimeType,
            Expr::value(refresh.mime_type.clone()),
        )
        .col_expr(
            data::Column::OriginalExtension,
            Expr::value(refresh.original_extension.clone()),
        )
        .col_expr(
            data::Column::OriginalMimeType,
            Expr::value(refresh.original_mime_type.clone()),
        )
        .col_expr(
            data::Column::LoaderEngine,
            Expr::value(refresh.loader_engine.clone()),
        )
        .col_expr(
            data::Column::RawContentHash,
            Expr::value(refresh.raw_content_hash.clone()),
        )
        .col_expr(data::Column::DataSize, Expr::value(refresh.data_size))
        .col_expr(data::Column::NodeSet, Expr::value(refresh.node_set.clone()))
        .col_expr(
            data::Column::ExternalMetadata,
            Expr::value(refresh.external_metadata.clone()),
        )
        .col_expr(data::Column::UpdatedAt, Expr::value(Some(updated_at)));
    if let Some(label) = &refresh.label {
        update = update.col_expr(data::Column::Label, Expr::value(Some(label.clone())));
    }
    if let Some(system_metadata) = &refresh.system_metadata {
        update = update.col_expr(
            data::Column::SystemMetadata,
            Expr::value(Some(system_metadata.clone())),
        );
    }
    let id = uuid_hex::to_hex(data_id);
    let result = update
        .filter(data::Column::Id.eq(id.clone()))
        .filter(expected.unchanged())
        .exec(db)
        .await
        .map_err(map_sea_err)?;
    refresh_outcome(db, &id, data_id, result.rows_affected, updated_at).await
}

#[instrument(
    name = "cognee.db.relational.data.count_data_dataset_links",
    level = "info",
    skip_all,
    fields(
        cognee.db.system = tracing::field::Empty,
        cognee.db.row_count = tracing::field::Empty,
    ),
    err,
)]
pub async fn count_data_dataset_links(
    db: &DatabaseConnection,
    data_id: Uuid,
) -> Result<usize, DatabaseError> {
    Span::current().record(COGNEE_DB_SYSTEM, database_system_label(db));
    // Rows are dataset-scoped: a row has one membership (its `dataset_id`),
    // or none once a delete has detached it.
    let count: u64 = data::Entity::find()
        .filter(data::Column::Id.eq(uuid_hex::to_hex(data_id)))
        .filter(data::Column::DatasetId.is_not_null())
        .count(db)
        .await
        .map_err(map_sea_err)?;
    Span::current().record(COGNEE_DB_ROW_COUNT, count as i64);
    Ok(count as usize)
}

/// Count the Data rows whose `last_accessed` is set — Python
/// `cleanup_unused_data`'s "has tracking run at all" check
/// (`cleanup_unused_data.py:63-66`), across every owner.
#[instrument(
    name = "cognee.db.relational.data.count_tracked_data",
    level = "info",
    skip_all,
    fields(
        cognee.db.system = tracing::field::Empty,
        cognee.db.row_count = tracing::field::Empty,
    ),
    err,
)]
pub async fn count_tracked_data(db: &DatabaseConnection) -> Result<usize, DatabaseError> {
    Span::current().record(COGNEE_DB_SYSTEM, database_system_label(db));
    let count: u64 = data::Entity::find()
        .filter(data::Column::LastAccessed.is_not_null())
        .count(db)
        .await
        .map_err(map_sea_err)?;
    Span::current().record(COGNEE_DB_ROW_COUNT, count as i64);
    Ok(count as usize)
}

/// The Data rows not accessed since `cutoff`: `last_accessed < cutoff` or
/// never accessed (`NULL`), as Python `_cleanup_via_sql`
/// (`cleanup_unused_data.py:122-124`). With `dataset_ids`, only rows in
/// those datasets (an empty list matches nothing). Oldest first, ties by id.
#[instrument(
    name = "cognee.db.relational.data.list_unused_data",
    level = "info",
    skip_all,
    fields(
        cognee.db.system = tracing::field::Empty,
        cognee.db.row_count = tracing::field::Empty,
    ),
    err,
)]
pub async fn list_unused_data(
    db: &DatabaseConnection,
    cutoff: DateTime<Utc>,
    dataset_ids: Option<&[Uuid]>,
) -> Result<Vec<Data>, DatabaseError> {
    Span::current().record(COGNEE_DB_SYSTEM, database_system_label(db));
    let mut query = data::Entity::find().filter(
        Condition::any()
            .add(data::Column::LastAccessed.lt(cutoff))
            .add(data::Column::LastAccessed.is_null()),
    );
    if let Some(ids) = dataset_ids {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let hex_ids: Vec<_> = ids.iter().map(|id| uuid_hex::to_hex(*id)).collect();
        query = query.filter(data::Column::DatasetId.is_in(hex_ids));
    }
    let rows: Vec<Data> = query
        .order_by_asc(data::Column::CreatedAt)
        .order_by_asc(data::Column::Id)
        .all(db)
        .await
        .map_err(map_sea_err)?
        .into_iter()
        .map(Data::from)
        .collect();
    Span::current().record(COGNEE_DB_ROW_COUNT, rows.len() as i64);
    Ok(rows)
}

/// Update only the `token_count` column for a Data record.
///
/// Mirrors the Python `update_document_token_count()` in
/// `cognee/tasks/documents/extract_chunks_from_documents.py`.
#[instrument(
    name = "cognee.db.relational.data.update_data_token_count",
    level = "info",
    skip_all,
    fields(cognee.db.system = tracing::field::Empty),
    err,
)]
pub async fn update_data_token_count(
    db: &DatabaseConnection,
    data_id: Uuid,
    token_count: i64,
) -> Result<(), DatabaseError> {
    Span::current().record(COGNEE_DB_SYSTEM, database_system_label(db));
    // Single UPDATE instead of find-then-update (2 round-trips -> 1). The
    // rows-affected count preserves the previous NotFound behaviour.
    let result = data::Entity::update_many()
        .col_expr(data::Column::TokenCount, Expr::value(token_count))
        .col_expr(data::Column::UpdatedAt, Expr::value(Some(Utc::now())))
        .filter(data::Column::Id.eq(uuid_hex::to_hex(data_id)))
        .exec(db)
        .await
        .map_err(map_sea_err)?;

    if result.rows_affected == 0 {
        return Err(DatabaseError::NotFound(format!("Data {data_id} not found")));
    }
    Ok(())
}

/// Update `last_accessed` for a batch of Data records identified by their IDs.
///
/// This is a no-op when `data_ids` is empty.
#[instrument(
    name = "cognee.db.relational.data.update_last_accessed",
    level = "info",
    skip_all,
    fields(cognee.db.system = tracing::field::Empty),
    err,
)]
pub async fn update_last_accessed(
    db: &DatabaseConnection,
    data_ids: &[Uuid],
    timestamp: DateTime<Utc>,
) -> Result<(), DatabaseError> {
    Span::current().record(COGNEE_DB_SYSTEM, database_system_label(db));
    if data_ids.is_empty() {
        return Ok(());
    }

    // Single UPDATE ... WHERE id IN (...) instead of N×(find + update) round-trips.
    let hex_ids: Vec<_> = data_ids.iter().map(|id| uuid_hex::to_hex(*id)).collect();
    data::Entity::update_many()
        .col_expr(data::Column::LastAccessed, Expr::value(Some(timestamp)))
        .filter(data::Column::Id.is_in(hex_ids))
        .exec(db)
        .await
        .map_err(map_sea_err)?;

    Ok(())
}

/// The dataset key a `Data.pipeline_status` entry is written under.
///
/// Python writes `str(dataset.id)` — the dashed 36-character form
/// (`run_tasks_data_item.py:171-172`) — and clears the same
/// (`rollback.py:88`). Every other id Rust stores is `uuid_hex::to_hex`, so
/// this is the one place the two SDKs disagree on encoding, and the one place
/// that disagreement is spelled out. Writers must use this helper, never
/// `to_hex`, or a Python run will not see the marker Rust wrote and will
/// re-process data Rust already cognified.
///
/// [`mark_cognify_pipeline_status_complete`] is the one writer;
/// [`get_cognify_completed_data_ids`] and the two clearers below are the
/// readers. They live together on purpose — encoding the key in one place is
/// what keeps them from drifting apart again.
pub fn pipeline_status_dataset_key(dataset_id: Uuid) -> String {
    dataset_id.to_string()
}

/// The pipeline name completion markers for cognify are written under.
///
/// Python's `cognify()` runs its per-item task chain under
/// `pipeline_name="cognify_pipeline"`, so its markers land here
/// (`run_tasks_data_item.py`). The clearers below and the run sweep are
/// hard-coded to the same key.
const COGNIFY_PIPELINE_STATUS_KEY: &str = "cognify_pipeline";

/// The value Python writes into `pipeline_status[<pipeline>][<dataset>]` for a
/// data item it finished.
///
/// `DataItemStatus.DATA_ITEM_PROCESSING_COMPLETED`
/// (`cognee/modules/pipelines/models/DataItemStatus.py`) is a `str`-valued
/// enum, so it serialises as this bare string. A shared database means the two
/// SDKs must agree on it byte for byte, or each re-processes what the other
/// finished.
pub const DATA_ITEM_PROCESSING_COMPLETED: &str = "DATA_ITEM_PROCESSING_COMPLETED";

/// Mark `data_id` complete for `dataset_id`'s cognify pipeline.
///
/// Writes under [`pipeline_status_dataset_key`] — Python's dashed form — and
/// leaves every other pipeline's entry, and every other dataset's entry under
/// `cognify_pipeline`, untouched. A `Data` row that does not exist is a no-op,
/// matching the clearers: a caller may hand us items that were never
/// persisted.
///
/// A `pipeline_status` value that is not an object, or a `cognify_pipeline`
/// entry that is not an object, is replaced rather than refused. The column is
/// free-form JSON, and declining to write a marker over a corrupt value would
/// only make the run redo its work forever.
///
/// The span reports `cognee.db.row_count` the way the clearers do: `1` when a
/// row was updated, `0` when the `Data` row was absent and the call no-opped.
#[instrument(
    name = "cognee.db.relational.data.mark_cognify_pipeline_status_complete",
    level = "info",
    skip_all,
    fields(
        cognee.db.system = tracing::field::Empty,
        cognee.db.row_count = tracing::field::Empty,
    ),
    err,
)]
pub async fn mark_cognify_pipeline_status_complete(
    db: &DatabaseConnection,
    data_id: Uuid,
    dataset_id: Uuid,
) -> Result<(), DatabaseError> {
    write_pipeline_status_complete(db, data_id, dataset_id, COGNIFY_PIPELINE_STATUS_KEY, None).await
}

/// Mark `data_id` complete for `dataset_id` under the named pipeline's
/// `pipeline_status` entry (Python `mark_data_processed(..., pipeline_names=...)`
/// writes one entry per name, e.g. `code_graph_pipeline`).
///
/// The same encoding and tolerance as [`mark_cognify_pipeline_status_complete`],
/// which is this function with `"cognify_pipeline"`.
#[instrument(
    name = "cognee.db.relational.data.mark_pipeline_status_complete",
    level = "info",
    skip_all,
    fields(
        cognee.db.system = tracing::field::Empty,
        cognee.db.row_count = tracing::field::Empty,
        cognee.pipeline.name = pipeline_name,
    ),
    err,
)]
pub async fn mark_pipeline_status_complete(
    db: &DatabaseConnection,
    data_id: Uuid,
    dataset_id: Uuid,
    pipeline_name: &str,
) -> Result<(), DatabaseError> {
    write_pipeline_status_complete(db, data_id, dataset_id, pipeline_name, None).await
}

/// [`mark_cognify_pipeline_status_complete`] bound to the content the run
/// processed: the marker lands only while the row's `content_hash` still
/// equals `content_hash`.
///
/// A pinned re-add of new content (`update()`) resets `pipeline_status` in
/// the statement that changes `content_hash`
/// ([`refresh_pinned_data_row`]). A cognify of the old content that finishes
/// after it must not mark the new content complete: the next incremental run
/// would skip content that was never cognified. Here its marker is dropped
/// instead (a debug log, not an error), and the next run cognifies the new
/// content. Every pipeline that knows the content it processed uses this;
/// the unbound form is for callers that do not.
#[instrument(
    name = "cognee.db.relational.data.mark_cognify_pipeline_status_complete",
    level = "info",
    skip_all,
    fields(
        cognee.db.system = tracing::field::Empty,
        cognee.db.row_count = tracing::field::Empty,
    ),
    err,
)]
pub async fn mark_cognify_pipeline_status_complete_for_content(
    db: &DatabaseConnection,
    data_id: Uuid,
    dataset_id: Uuid,
    content_hash: &str,
) -> Result<(), DatabaseError> {
    write_pipeline_status_complete(
        db,
        data_id,
        dataset_id,
        COGNIFY_PIPELINE_STATUS_KEY,
        Some(content_hash),
    )
    .await
}

/// [`mark_pipeline_status_complete`] bound to the content the pipeline
/// processed, as [`mark_cognify_pipeline_status_complete_for_content`] is.
#[instrument(
    name = "cognee.db.relational.data.mark_pipeline_status_complete",
    level = "info",
    skip_all,
    fields(
        cognee.db.system = tracing::field::Empty,
        cognee.db.row_count = tracing::field::Empty,
        cognee.pipeline.name = pipeline_name,
    ),
    err,
)]
pub async fn mark_pipeline_status_complete_for_content(
    db: &DatabaseConnection,
    data_id: Uuid,
    dataset_id: Uuid,
    pipeline_name: &str,
    content_hash: &str,
) -> Result<(), DatabaseError> {
    write_pipeline_status_complete(db, data_id, dataset_id, pipeline_name, Some(content_hash)).await
}

/// The body of both markers, recording on the caller's span.
///
/// The marker is written through [`swap_pipeline_status`], so a concurrent
/// write of another entry on the same row — the early-indexing marker lands on
/// the same `Data` row as the cognify marker in one run — cannot be lost.
async fn write_pipeline_status_complete(
    db: &DatabaseConnection,
    data_id: Uuid,
    dataset_id: Uuid,
    pipeline_name: &str,
    content_hash: Option<&str>,
) -> Result<(), DatabaseError> {
    Span::current().record(COGNEE_DB_SYSTEM, database_system_label(db));
    let id = uuid_hex::to_hex(data_id);
    let written = swap_pipeline_status(db, &id, None, content_hash, |current| {
        with_completion_marker(current, pipeline_name, dataset_id).map(Some)
    })
    .await?;
    if !written && content_hash.is_some() {
        tracing::debug!(
            data_id = %data_id,
            pipeline = pipeline_name,
            "completion marker not written: the row is gone or its content changed since the \
             pipeline read it"
        );
    }
    Span::current().record(COGNEE_DB_ROW_COUNT, i64::from(written));
    Ok(())
}

/// How many times [`swap_pipeline_status`] re-reads a row whose
/// `pipeline_status` another writer changed between its read and its write.
/// Each retry means some other writer made progress on the same row, so a
/// bound this high is only ever reached by a writer that never stops
/// rewriting the column.
const PIPELINE_STATUS_SWAP_ATTEMPTS: usize = 64;

/// Rewrite one row's `pipeline_status` without losing a concurrent writer's
/// update.
///
/// `pipeline_status` is one JSON text column holding every pipeline's
/// markers, so every change to it is a read-modify-write. A plain
/// read-then-`UPDATE` loses an update when two writers interleave (two
/// pipelines marking the same row in one run). This is a compare-and-swap
/// instead: the `UPDATE` only applies `WHERE pipeline_status` still equals the
/// value `edit` was computed from (`IS NULL` for an absent value), and on a
/// miss the row is re-read and `edit` re-run.
///
/// That one conditional statement is atomic on both backends without an
/// explicit transaction: SQLite runs it under its single writer lock, and
/// Postgres re-evaluates the `WHERE` against the newest row version after
/// waiting on a concurrent writer's row lock (READ COMMITTED), so the second
/// of two racing writers matches zero rows and retries rather than
/// overwriting. At a stricter Postgres isolation level (REPEATABLE READ or
/// SERIALIZABLE as the server or role default) the waiting writer instead
/// fails with a serialization error (SQLSTATE 40001), which this function
/// returns as an error rather than retrying: the marker write fails, but no
/// update is lost. A read-then-write transaction would need `SELECT ... FOR
/// UPDATE` on Postgres and `BEGIN IMMEDIATE` on SQLite, which sea-orm's
/// deferred `begin()` cannot issue.
///
/// `edit` gets the current value and returns `None` to leave the row alone,
/// or `Some(new)` to write `new` (`Some(None)` writes `NULL`). `snapshot` is
/// the value the caller already read, if any, to save the first read.
///
/// `content_hash`, when set, binds the write to that content: the `UPDATE`
/// also requires `content_hash` to still equal it, and a row whose content
/// has changed is left alone. A completion marker passes the hash of the
/// content its pipeline processed, so a marker computed for content that a
/// pinned re-add has since replaced (which resets `pipeline_status` in the
/// same statement that changes `content_hash`) cannot land on the new
/// content — it would otherwise retry on the reset value and mark content
/// complete that no pipeline ever processed. The same single statement keeps
/// the check atomic on both backends.
///
/// Returns whether a write landed: `false` for a missing row, a row whose
/// content no longer matches `content_hash`, or an `edit` that declined.
async fn swap_pipeline_status<F>(
    db: &DatabaseConnection,
    id: &str,
    snapshot: Option<Option<String>>,
    content_hash: Option<&str>,
    mut edit: F,
) -> Result<bool, DatabaseError>
where
    F: FnMut(Option<&str>) -> Result<Option<Option<String>>, DatabaseError>,
{
    let mut snapshot = snapshot;
    for _ in 0..PIPELINE_STATUS_SWAP_ATTEMPTS {
        let current = match snapshot.take() {
            Some(current) => current,
            None => {
                let model = data::Entity::find_by_id(id.to_owned())
                    .one(db)
                    .await
                    .map_err(map_sea_err)?;
                let Some(model) = model else {
                    return Ok(false);
                };
                if content_hash.is_some_and(|hash| hash != model.content_hash) {
                    return Ok(false);
                }
                model.pipeline_status
            }
        };
        let Some(new_status) = edit(current.as_deref())? else {
            return Ok(false);
        };
        let unchanged = match current {
            Some(current) => data::Column::PipelineStatus.eq(current),
            None => data::Column::PipelineStatus.is_null(),
        };
        let mut update = data::Entity::update_many()
            .col_expr(data::Column::PipelineStatus, Expr::value(new_status))
            .col_expr(data::Column::UpdatedAt, Expr::value(Some(Utc::now())))
            .filter(data::Column::Id.eq(id.to_owned()))
            .filter(unchanged);
        if let Some(hash) = content_hash {
            update = update.filter(data::Column::ContentHash.eq(hash.to_owned()));
        }
        let result = update.exec(db).await.map_err(map_sea_err)?;
        if result.rows_affected > 0 {
            return Ok(true);
        }
        // Another writer changed the column (or deleted the row) since the
        // read: re-read and re-apply the edit on its result.
    }
    Err(DatabaseError::QueryError(format!(
        "pipeline_status of Data {id} kept changing under \
         {PIPELINE_STATUS_SWAP_ATTEMPTS} attempts to update it"
    )))
}

/// `status` with `pipeline_status[pipeline_name][<dataset key>]` set to
/// [`DATA_ITEM_PROCESSING_COMPLETED`], serialised. A value that is not an
/// object, or a pipeline entry that is not one, is replaced (see
/// [`mark_cognify_pipeline_status_complete`]).
fn with_completion_marker(
    status: Option<&str>,
    pipeline_name: &str,
    dataset_id: Uuid,
) -> Result<Option<String>, DatabaseError> {
    let mut top_map = match status.map(serde_json::from_str::<serde_json::Value>) {
        Some(Ok(serde_json::Value::Object(map))) => map,
        _ => serde_json::Map::new(),
    };
    let inner = top_map
        .entry(pipeline_name.to_string())
        .or_insert_with(|| serde_json::Value::Object(Default::default()));
    if !inner.is_object() {
        *inner = serde_json::Value::Object(Default::default());
    }
    if let serde_json::Value::Object(inner_map) = inner {
        inner_map.insert(
            pipeline_status_dataset_key(dataset_id),
            serde_json::Value::String(DATA_ITEM_PROCESSING_COMPLETED.to_string()),
        );
    }
    serialize_pipeline_status(&serde_json::Value::Object(top_map)).map(Some)
}

/// `status` with every `dataset_keys` entry removed from the pipelines in
/// `pipelines` (`None`: from every pipeline), for the clearers.
///
/// Returns `None` when nothing was removed (the row is left alone). Otherwise
/// the new value: an emptied pipeline entry in scope is dropped, and an
/// emptied `pipeline_status` becomes `NULL` (`Some(None)`). A value that is
/// absent, unparseable or not an object has nothing to clear.
fn without_dataset_entries(
    status: Option<&str>,
    dataset_keys: &[String],
    pipelines: Option<&[&str]>,
) -> Result<Option<Option<String>>, DatabaseError> {
    let Some(status) = status else {
        return Ok(None);
    };
    let Ok(serde_json::Value::Object(mut top_map)) = serde_json::from_str(status) else {
        return Ok(None);
    };
    let in_scope = |name: &str| pipelines.is_none_or(|names| names.contains(&name));

    let mut modified = false;
    for (name, inner) in top_map.iter_mut() {
        if !in_scope(name) {
            continue;
        }
        if let serde_json::Value::Object(inner_map) = inner {
            for key in dataset_keys {
                modified |= inner_map.remove(key).is_some();
            }
        }
    }
    if !modified {
        return Ok(None);
    }
    top_map.retain(|name, value| {
        !in_scope(name) || !matches!(value, serde_json::Value::Object(map) if map.is_empty())
    });

    if top_map.is_empty() {
        Ok(Some(None))
    } else {
        serialize_pipeline_status(&serde_json::Value::Object(top_map)).map(|s| Some(Some(s)))
    }
}

fn serialize_pipeline_status(value: &serde_json::Value) -> Result<String, DatabaseError> {
    serde_json::to_string(value)
        .map_err(|e| DatabaseError::QueryError(format!("Failed to serialize pipeline_status: {e}")))
}

/// The subset of `data_ids` already marked complete for `dataset_id`'s cognify
/// pipeline.
///
/// Tolerates both key encodings on read for the same reason the clearers do —
/// a shared database may carry hex-form markers written before
/// [`pipeline_status_dataset_key`] existed. Only the dashed form is ever
/// written.
#[instrument(
    name = "cognee.db.relational.data.get_cognify_completed_data_ids",
    level = "info",
    skip_all,
    fields(
        cognee.db.system = tracing::field::Empty,
        cognee.db.row_count = tracing::field::Empty,
    ),
    err,
)]
pub async fn get_cognify_completed_data_ids(
    db: &DatabaseConnection,
    dataset_id: Uuid,
    data_ids: &[Uuid],
) -> Result<BTreeSet<Uuid>, DatabaseError> {
    read_pipeline_completed_data_ids(db, dataset_id, data_ids, COGNIFY_PIPELINE_STATUS_KEY).await
}

/// The subset of `data_ids` marked complete for `dataset_id` under the named
/// pipeline's `pipeline_status` entry (e.g. `indexing_pipeline`): the reader
/// of [`mark_pipeline_status_complete`], as
/// [`get_cognify_completed_data_ids`] is of the cognify marker.
#[instrument(
    name = "cognee.db.relational.data.get_pipeline_completed_data_ids",
    level = "info",
    skip_all,
    fields(
        cognee.db.system = tracing::field::Empty,
        cognee.db.row_count = tracing::field::Empty,
        cognee.pipeline.name = pipeline_name,
    ),
    err,
)]
pub async fn get_pipeline_completed_data_ids(
    db: &DatabaseConnection,
    dataset_id: Uuid,
    data_ids: &[Uuid],
    pipeline_name: &str,
) -> Result<BTreeSet<Uuid>, DatabaseError> {
    read_pipeline_completed_data_ids(db, dataset_id, data_ids, pipeline_name).await
}

/// The body of both readers, recording on the caller's span.
async fn read_pipeline_completed_data_ids(
    db: &DatabaseConnection,
    dataset_id: Uuid,
    data_ids: &[Uuid],
    pipeline_name: &str,
) -> Result<BTreeSet<Uuid>, DatabaseError> {
    Span::current().record(COGNEE_DB_SYSTEM, database_system_label(db));
    let mut completed = BTreeSet::new();
    if data_ids.is_empty() {
        Span::current().record(COGNEE_DB_ROW_COUNT, 0i64);
        return Ok(completed);
    }

    let dataset_keys = pipeline_status_dataset_key_variants(dataset_id);
    let hex_ids: Vec<String> = data_ids.iter().map(|id| uuid_hex::to_hex(*id)).collect();

    // Chunked for the same reason `clear_pipeline_status_for_dataset` chunks:
    // one `IN (...)` per 500 ids keeps the statement under the driver's
    // bound-variable cap.
    const READ_CHUNK: usize = 500;
    for chunk in hex_ids.chunks(READ_CHUNK) {
        let models = data::Entity::find()
            .filter(data::Column::Id.is_in(chunk.to_vec()))
            .all(db)
            .await
            .map_err(map_sea_err)?;

        for model in models {
            let Some(ref status_json) = model.pipeline_status else {
                continue;
            };
            let parsed: serde_json::Value = serde_json::from_str(status_json)
                .unwrap_or(serde_json::Value::Object(Default::default()));
            let marked = parsed
                .get(pipeline_name)
                .map(|inner| {
                    dataset_keys.iter().any(|key| {
                        inner.get(key).and_then(serde_json::Value::as_str)
                            == Some(DATA_ITEM_PROCESSING_COMPLETED)
                    })
                })
                .unwrap_or(false);
            if !marked {
                continue;
            }
            match uuid_hex::from_hex(&model.id) {
                Ok(id) => {
                    completed.insert(id);
                }
                Err(e) => {
                    // A row id that does not parse cannot be matched against
                    // the caller's list; treating it as unmarked only costs a
                    // redo, which is always the safe direction.
                    warn!(
                        data_id = %model.id,
                        "skipping a completion marker on an unparseable data id: {e}"
                    );
                }
            }
        }
    }

    Span::current().record(COGNEE_DB_ROW_COUNT, completed.len() as i64);
    Ok(completed)
}

/// Both encodings a dataset key may appear under in a database Rust and Python
/// share: Python's dashed form, and the dashless hex form Rust wrote before
/// [`pipeline_status_dataset_key`] existed. Clearing must tolerate both —
/// otherwise Rust's cleanup silently misses every Python-written marker and
/// Python goes on skipping data whose artifacts Rust just deleted. Nothing may
/// write the second form.
fn pipeline_status_dataset_key_variants(dataset_id: Uuid) -> [String; 2] {
    [
        pipeline_status_dataset_key(dataset_id),
        uuid_hex::to_hex(dataset_id),
    ]
}

/// Clear `pipeline_status` JSON entries keyed by the given `dataset_id`
/// from all `Data` records of that dataset (`data.dataset_id`).
///
/// Tolerates both key encodings — see
/// [`pipeline_status_dataset_key_variants`].
///
/// This mirrors the Python cleanup in `delete_dataset.py` lines 33-54.
/// Must be called **before** the rows are detached
/// (`detach_data_from_dataset` clears `data.dataset_id`), since the column is
/// how the dataset's `Data` records are found.
///
/// Returns the number of `Data` records whose `pipeline_status` was modified.
#[instrument(
    name = "cognee.db.relational.data.clear_pipeline_status_for_dataset",
    level = "info",
    skip_all,
    fields(
        cognee.db.system = tracing::field::Empty,
        cognee.db.row_count = tracing::field::Empty,
    ),
    err,
)]
pub async fn clear_pipeline_status_for_dataset(
    db: &DatabaseConnection,
    dataset_id: Uuid,
) -> Result<usize, DatabaseError> {
    Span::current().record(COGNEE_DB_SYSTEM, database_system_label(db));
    // The dataset's rows, in one query on the indexed `data.dataset_id`.
    // Updates stay per-row because each row's pipeline_status JSON is mutated
    // independently, and only rows that actually change are written back —
    // each through `swap_pipeline_status`, seeded with the value read here, so
    // a marker written concurrently is not overwritten.
    let models = data::Entity::find()
        .filter(data::Column::DatasetId.eq(uuid_hex::to_hex(dataset_id)))
        .all(db)
        .await
        .map_err(map_sea_err)?;
    if models.is_empty() {
        Span::current().record(COGNEE_DB_ROW_COUNT, 0i64);
        return Ok(0);
    }

    let dataset_keys = pipeline_status_dataset_key_variants(dataset_id);
    let mut updated_count = 0usize;

    for model in models {
        if model.pipeline_status.is_none() {
            continue;
        }
        let written = swap_pipeline_status(
            db,
            &model.id,
            Some(model.pipeline_status),
            None,
            |current| without_dataset_entries(current, &dataset_keys, None),
        )
        .await?;
        if written {
            updated_count += 1;
        }
    }

    Span::current().record(COGNEE_DB_ROW_COUNT, updated_count as i64);
    Ok(updated_count)
}

/// Clear the named pipelines' entries for `dataset_id` from a single Data
/// record's `pipeline_status` JSON; every other entry is kept. Python's
/// `reset_data_pipeline_status(data_id, dataset_id, pipeline_names=...)`,
/// which the code graph uses to mark a repository for re-extraction by the
/// next cognify (`cognify_pipeline` and `code_graph_pipeline`).
///
/// Tolerates both key encodings (see
/// [`pipeline_status_dataset_key_variants`]); a pipeline entry left empty is
/// removed, and a `pipeline_status` left empty becomes `NULL`, as the other
/// clearers do. A missing row is a no-op.
///
/// Returns whether the row's `pipeline_status` changed.
#[instrument(
    name = "cognee.db.relational.data.clear_pipeline_status_for_data",
    level = "info",
    skip_all,
    fields(
        cognee.db.system = tracing::field::Empty,
        cognee.db.row_count = tracing::field::Empty,
    ),
    err,
)]
pub async fn clear_pipeline_status_for_data(
    db: &DatabaseConnection,
    data_id: Uuid,
    dataset_id: Uuid,
    pipeline_names: &[&str],
) -> Result<bool, DatabaseError> {
    Span::current().record(COGNEE_DB_SYSTEM, database_system_label(db));
    let dataset_keys = pipeline_status_dataset_key_variants(dataset_id);
    let written = swap_pipeline_status(db, &uuid_hex::to_hex(data_id), None, None, |current| {
        without_dataset_entries(current, &dataset_keys, Some(pipeline_names))
    })
    .await?;
    Span::current().record(COGNEE_DB_ROW_COUNT, i64::from(written));
    Ok(written)
}

/// Clear only the `cognify_pipeline` entry for `dataset_id` from a single
/// Data record's `pipeline_status` JSON. All other entries are preserved.
///
/// Mirrors Python `_forget_data_memory` lines 343-348. Tolerates both key
/// encodings — see [`pipeline_status_dataset_key_variants`].
#[instrument(
    name = "cognee.db.relational.data.clear_cognify_pipeline_status_for_data",
    level = "info",
    skip_all,
    fields(
        cognee.db.system = tracing::field::Empty,
    ),
    err,
)]
pub async fn clear_cognify_pipeline_status_for_data(
    db: &DatabaseConnection,
    data_id: Uuid,
    dataset_id: Uuid,
) -> Result<(), DatabaseError> {
    Span::current().record(COGNEE_DB_SYSTEM, database_system_label(db));
    let dataset_keys = pipeline_status_dataset_key_variants(dataset_id);
    swap_pipeline_status(db, &uuid_hex::to_hex(data_id), None, None, |current| {
        without_dataset_entries(current, &dataset_keys, Some(&[COGNIFY_PIPELINE_STATUS_KEY]))
    })
    .await?;
    Ok(())
}

#[instrument(
    name = "cognee.db.relational.data.list_datasets_for_data",
    level = "info",
    skip_all,
    fields(
        cognee.db.system = tracing::field::Empty,
        cognee.db.row_count = tracing::field::Empty,
    ),
    err,
)]
pub async fn list_datasets_for_data(
    db: &DatabaseConnection,
    data_id: Uuid,
) -> Result<Vec<Dataset>, DatabaseError> {
    Span::current().record(COGNEE_DB_SYSTEM, database_system_label(db));
    // A dataset-scoped row has at most one dataset: the one in its
    // `dataset_id` column, when that dataset still exists.
    let dataset_id = data::Entity::find_by_id(uuid_hex::to_hex(data_id))
        .one(db)
        .await
        .map_err(map_sea_err)?
        .and_then(|row| row.dataset_id);
    let datasets: Vec<Dataset> = match dataset_id {
        Some(dataset_id) => dataset::Entity::find_by_id(dataset_id)
            .one(db)
            .await
            .map_err(map_sea_err)?
            .into_iter()
            .map(Dataset::from)
            .collect(),
        None => Vec::new(),
    };
    Span::current().record(COGNEE_DB_ROW_COUNT, datasets.len() as i64);
    Ok(datasets)
}
