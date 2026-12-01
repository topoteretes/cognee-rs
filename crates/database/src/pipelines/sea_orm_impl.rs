use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use chrono::Utc;
use cognee_utils::sanitize::sanitize_json;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, Condition, DatabaseConnection, EntityTrait, JoinType,
    QueryFilter, QueryOrder, QuerySelect, RelationTrait,
};
use serde_json::json;
use uuid::Uuid;

use crate::conversions::{domain_status_to_entity, entity_status_to_domain};
use crate::entities::{dataset, pipeline_run, pipeline_run_payload_field};
use crate::types::{DatabaseError, PipelineRun, PipelineRunStatus};
use crate::uuid_hex;

use super::repository::{
    GraphBuildEvidence, PipelineRunEntry, PipelineRunListQuery, PipelineRunRepository,
    PipelineRunRow, PipelineRunWithAttributionRow, StampedRun,
};

/// Bound parameters [`PipelineRunRepository::list_runs`] puts into **one**
/// statement for its visibility lists. SQLite (≥ 3.32) accepts 32 766 binds
/// per statement and Postgres 65 535; this leaves headroom for the few other
/// binds of the statement (dataset, pipeline name, limit, offset).
pub const LIST_RUNS_MAX_BINDS: usize = 30_000;

/// Largest `offset + limit` the listing serves once the visibility lists no
/// longer fit one statement: each chunked statement then fetches that many
/// rows to merge, so the window bounds the memory a single request can pin.
pub const LIST_RUNS_CHUNKED_WINDOW: u64 = 5_000;

/// A row of the runs projection, before conversion.
type RawRunRow = (
    String,
    chrono::DateTime<Utc>,
    pipeline_run::PipelineRunStatus,
    String,
    String,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
);

/// SeaORM-backed implementation of [`PipelineRunRepository`].
///
/// Wraps a shared `DatabaseConnection`. All methods write or query the
/// `pipeline_runs` table using the "new row per status transition" pattern,
/// matching both Python's writing pattern and the cross-SDK audit trail
/// requirement.
pub struct SeaOrmPipelineRunRepository {
    db: Arc<DatabaseConnection>,
    /// See [`Self::with_list_bind_limit`].
    list_bind_limit: usize,
}

impl SeaOrmPipelineRunRepository {
    /// The `pipeline_runs` rows that are still in flight: the latest row per
    /// `pipeline_run_id`, kept only when that row is `Initiated` or `Started`.
    ///
    /// Find all `pipeline_run_id`s whose latest row has no more recent
    /// `Completed` / `Errored` successor. Implemented by fetching every row
    /// ordered by `created_at DESC` and keeping the first one seen per
    /// `pipeline_run_id`.
    ///
    /// The candidate set of [`PipelineRunRepository::list_unterminated_runs`].
    async fn latest_in_flight_rows(&self) -> Result<Vec<pipeline_run::Model>, DatabaseError> {
        let all_rows = pipeline_run::Entity::find()
            .order_by_desc(pipeline_run::Column::CreatedAt)
            .all(self.db.as_ref())
            .await
            .map_err(|e| {
                DatabaseError::QueryError(format!("in-flight pipeline-run scan failed: {e}"))
            })?;

        // Collect the latest row per pipeline_run_id.
        let mut latest_per_run: HashMap<String, pipeline_run::Model> = HashMap::new();
        for row in all_rows {
            latest_per_run
                .entry(row.pipeline_run_id.clone())
                .or_insert(row);
        }

        Ok(latest_per_run
            .into_values()
            .filter(|row| {
                matches!(
                    row.status,
                    pipeline_run::PipelineRunStatus::Initiated
                        | pipeline_run::PipelineRunStatus::Started
                )
            })
            .collect())
    }

    /// Create a new repository backed by the given database connection.
    pub fn new(db: Arc<DatabaseConnection>) -> Self {
        Self {
            db,
            list_bind_limit: LIST_RUNS_MAX_BINDS,
        }
    }

    /// Override [`LIST_RUNS_MAX_BINDS`], the visibility binds
    /// [`PipelineRunRepository::list_runs`] puts into one statement before it
    /// switches to the chunked path (at least 1). Lower it for a backend
    /// built with a smaller bind limit, or to exercise the chunked path in
    /// tests.
    pub fn with_list_bind_limit(mut self, binds: usize) -> Self {
        self.list_bind_limit = binds.max(1);
        self
    }

    /// One statement of the runs projection (`pipeline_runs` LEFT JOIN
    /// `datasets`), newest first with `id` breaking `created_at` ties (Python
    /// `get_activity_router.py:164-167@37f788bd2`: without the tie-break,
    /// OFFSET paging re-serves rows sharing a timestamp).
    async fn fetch_runs(
        &self,
        dataset_id: Option<Uuid>,
        pipeline_name: Option<&str>,
        visibility: Option<Condition>,
        limit: u64,
        offset: u64,
    ) -> Result<Vec<PipelineRunWithAttributionRow>, DatabaseError> {
        // The `users` table is not part of this schema: `owner_email` is
        // always `None`, and callers resolve emails out of band.
        let mut query = pipeline_run::Entity::find()
            .select_only()
            .column(pipeline_run::Column::Id)
            .column(pipeline_run::Column::CreatedAt)
            .column(pipeline_run::Column::Status)
            .column(pipeline_run::Column::PipelineRunId)
            .column(pipeline_run::Column::PipelineName)
            .column(pipeline_run::Column::PipelineId)
            .column(pipeline_run::Column::DatasetId)
            .column_as(dataset::Column::Name, "dataset_name")
            .column_as(dataset::Column::OwnerId, "dataset_owner_id")
            .column(pipeline_run::Column::UserId)
            .join(JoinType::LeftJoin, pipeline_run::Relation::Dataset.def())
            .order_by_desc(pipeline_run::Column::CreatedAt)
            .order_by_desc(pipeline_run::Column::Id)
            .limit(limit);
        if offset > 0 {
            query = query.offset(offset);
        }
        if let Some(did) = dataset_id {
            query = query.filter(pipeline_run::Column::DatasetId.eq(uuid_hex::to_hex(did)));
        }
        if let Some(name) = pipeline_name {
            query = query.filter(pipeline_run::Column::PipelineName.eq(name));
        }
        if let Some(condition) = visibility {
            query = query.filter(condition);
        }

        let raw: Vec<RawRunRow> = query
            .into_tuple()
            .all(self.db.as_ref())
            .await
            .map_err(|e| DatabaseError::QueryError(format!("pipeline-runs listing failed: {e}")))?;

        let mut rows = Vec::with_capacity(raw.len());
        for (
            id_hex,
            created_at,
            status,
            pipeline_run_hex,
            pipeline_name,
            pipeline_id_hex,
            dataset_id_hex,
            dataset_name,
            owner_id_hex,
            user_id_hex,
        ) in raw
        {
            // `dataset_id` is nullable — an ad-hoc run without a dataset — and
            // the LEFT JOIN yields NULL name/owner when the dataset is gone.
            let lenient =
                |hex: Option<String>| hex.as_deref().and_then(|s| uuid_hex::from_hex(s).ok());
            rows.push(PipelineRunWithAttributionRow {
                id: uuid_hex::from_hex(&id_hex)
                    .map_err(|e| DatabaseError::QueryError(format!("invalid id hex: {e}")))?,
                created_at,
                status: entity_status_to_domain(status),
                pipeline_run_id: uuid_hex::from_hex(&pipeline_run_hex).map_err(|e| {
                    DatabaseError::QueryError(format!("invalid pipeline_run_id hex: {e}"))
                })?,
                pipeline_name,
                pipeline_id: uuid_hex::from_hex(&pipeline_id_hex).map_err(|e| {
                    DatabaseError::QueryError(format!("invalid pipeline_id hex: {e}"))
                })?,
                dataset_id: lenient(dataset_id_hex),
                dataset_name,
                owner_id: lenient(owner_id_hex),
                owner_email: None,
                user_id: lenient(user_id_hex),
            });
        }
        Ok(rows)
    }

    /// Whether a row on `datasets` — with `status`, when given — has a
    /// `pipeline_name` outside `excluded`.
    async fn run_exists(
        &self,
        datasets: &[String],
        status: Option<PipelineRunStatus>,
        excluded: &[&str],
    ) -> Result<bool, DatabaseError> {
        let mut query = pipeline_run::Entity::find()
            .filter(pipeline_run::Column::DatasetId.is_in(datasets.iter().cloned()));
        if let Some(status) = status {
            query = query.filter(pipeline_run::Column::Status.eq(domain_status_to_entity(status)));
        }
        if !excluded.is_empty() {
            query = query
                .filter(pipeline_run::Column::PipelineName.is_not_in(excluded.iter().copied()));
        }
        let row = query
            .one(self.db.as_ref())
            .await
            .map_err(|e| DatabaseError::QueryError(format!("pipeline run lookup failed: {e}")))?;
        Ok(row.is_some())
    }

    /// The `run_info` of the latest errored row on `datasets` whose
    /// `pipeline_name` is outside `excluded`; `None` when there is none.
    async fn latest_errored_run_info(
        &self,
        datasets: &[String],
        excluded: &[&str],
    ) -> Result<Option<Option<serde_json::Value>>, DatabaseError> {
        let mut query = pipeline_run::Entity::find()
            .filter(pipeline_run::Column::DatasetId.is_in(datasets.iter().cloned()))
            .filter(
                pipeline_run::Column::Status
                    .eq(domain_status_to_entity(PipelineRunStatus::Errored)),
            );
        if !excluded.is_empty() {
            query = query
                .filter(pipeline_run::Column::PipelineName.is_not_in(excluded.iter().copied()));
        }
        let row = query
            .order_by_desc(pipeline_run::Column::CreatedAt)
            .order_by_desc(pipeline_run::Column::Id)
            .one(self.db.as_ref())
            .await
            .map_err(|e| DatabaseError::QueryError(format!("errored run lookup failed: {e}")))?;
        Ok(row.map(|row| row.run_info))
    }
}

/// The `error` an errored run recorded in its `run_info` (`{"error": "..."}`).
fn run_info_error(run_info: Option<&serde_json::Value>) -> Option<String> {
    run_info?.get("error")?.as_str().map(str::to_string)
}

#[async_trait]
impl PipelineRunRepository for SeaOrmPipelineRunRepository {
    async fn log_pipeline_run(
        &self,
        pipeline_run_id: Uuid,
        pipeline_id: Uuid,
        pipeline_name: &str,
        dataset_id: Option<Uuid>,
        status: PipelineRunStatus,
        run_info: Option<serde_json::Value>,
    ) -> Result<Uuid, DatabaseError> {
        self.log_pipeline_run_entry(PipelineRunEntry {
            pipeline_run_id,
            pipeline_id,
            pipeline_name,
            dataset_id,
            status,
            run_info,
            user_id: None,
            parent_operation_id: None,
        })
        .await
    }

    async fn log_pipeline_run_entry(
        &self,
        entry: PipelineRunEntry<'_>,
    ) -> Result<Uuid, DatabaseError> {
        let PipelineRunEntry {
            pipeline_run_id,
            pipeline_id,
            pipeline_name,
            dataset_id,
            status,
            run_info,
            user_id,
            parent_operation_id,
        } = entry;
        let row_id = Uuid::new_v4();

        // `dataset_id` is nullable post-08-01; ad-hoc runs without a dataset
        // persist with `NULL` in the column rather than being silently dropped.
        let active = pipeline_run::ActiveModel {
            id: sea_orm::ActiveValue::Set(uuid_hex::to_hex(row_id)),
            created_at: sea_orm::ActiveValue::Set(Utc::now()),
            status: sea_orm::ActiveValue::Set(domain_status_to_entity(status)),
            pipeline_run_id: sea_orm::ActiveValue::Set(uuid_hex::to_hex(pipeline_run_id)),
            pipeline_name: sea_orm::ActiveValue::Set(pipeline_name.to_string()),
            pipeline_id: sea_orm::ActiveValue::Set(uuid_hex::to_hex(pipeline_id)),
            dataset_id: sea_orm::ActiveValue::Set(uuid_hex::to_hex_opt(dataset_id)),
            // This is the write path every production caller takes — the
            // watchers in `cognee_core::pipeline_run_registry` call this method
            // directly, so the `From<&PipelineRun>` conversion (which sanitizes
            // separately) never sees their payloads. `run_info_for_errored`
            // embeds an arbitrary error string that can quote offending source
            // text, and `run_info` is a `json` column whose Postgres parser
            // rejects the `\u0000` escape `serde_json` emits for an embedded
            // NUL. The watchers log-and-ignore a failure here, so an unstripped
            // NUL would leave the run recorded as `Started` with the error
            // never stored.
            run_info: sea_orm::ActiveValue::Set(run_info.map(sanitize_json)),
            user_id: sea_orm::ActiveValue::Set(uuid_hex::to_hex_opt(user_id)),
            parent_operation_id: sea_orm::ActiveValue::Set(uuid_hex::to_hex_opt(
                parent_operation_id,
            )),
        };

        active.insert(self.db.as_ref()).await.map_err(|e| {
            DatabaseError::QueryError(format!("log_pipeline_run insert failed: {e}"))
        })?;

        Ok(row_id)
    }

    async fn latest_status(
        &self,
        dataset_ids: &[Uuid],
        pipeline_name: &str,
    ) -> Result<HashMap<Uuid, PipelineRunStatus>, DatabaseError> {
        if dataset_ids.is_empty() {
            return Ok(HashMap::new());
        }

        let hex_ids: Vec<String> = dataset_ids.iter().map(|id| uuid_hex::to_hex(*id)).collect();

        // Fetch all matching rows, ordered by created_at DESC.
        // We then pick the first (most recent) per dataset_id.
        let rows = pipeline_run::Entity::find()
            .filter(pipeline_run::Column::PipelineName.eq(pipeline_name))
            .filter(pipeline_run::Column::DatasetId.is_in(hex_ids))
            .order_by_desc(pipeline_run::Column::CreatedAt)
            .all(self.db.as_ref())
            .await
            .map_err(|e| DatabaseError::QueryError(format!("latest_status query failed: {e}")))?;

        let mut result: HashMap<Uuid, PipelineRunStatus> = HashMap::new();
        for row in rows {
            let run: PipelineRun = row.into();
            // Only keep the first (most recent) entry per dataset_id.
            // Ad-hoc rows (dataset_id = None) are not surfaced by
            // latest_status — they don't belong to any dataset bucket the
            // caller asked about (the input filter was already keyed by
            // dataset_id, so a None row would not have matched the IN clause
            // anyway; we filter defensively here for clarity).
            if let Some(did) = run.dataset_id {
                result.entry(did).or_insert(run.status);
            }
        }

        Ok(result)
    }

    async fn list_recent(
        &self,
        dataset_id: Option<Uuid>,
        limit: u32,
    ) -> Result<Vec<PipelineRunRow>, DatabaseError> {
        let mut query = pipeline_run::Entity::find()
            .order_by_desc(pipeline_run::Column::CreatedAt)
            .limit(u64::from(limit));

        if let Some(did) = dataset_id {
            query = query.filter(pipeline_run::Column::DatasetId.eq(uuid_hex::to_hex(did)));
        }

        let rows = query
            .all(self.db.as_ref())
            .await
            .map_err(|e| DatabaseError::QueryError(format!("list_recent query failed: {e}")))?;

        Ok(rows.into_iter().map(PipelineRun::from).collect())
    }

    async fn list_recent_with_attribution(
        &self,
        dataset_id: Option<Uuid>,
        limit: u32,
    ) -> Result<Vec<PipelineRunWithAttributionRow>, DatabaseError> {
        self.fetch_runs(dataset_id, None, None, u64::from(limit), 0)
            .await
    }

    /// One statement with database-side `LIMIT` / `OFFSET` whenever the
    /// visibility lists fit [`LIST_RUNS_MAX_BINDS`] (see
    /// [`Self::with_list_bind_limit`]) — every realistic caller. Above that,
    /// the lists are split into chunks of at most that many ids, each chunk
    /// fetches its newest `offset + limit` rows, and the union is
    /// de-duplicated, re-sorted and re-paged here; that path requires
    /// `offset + limit <= LIST_RUNS_CHUNKED_WINDOW` and answers a
    /// `QueryError` beyond it rather than buffering an unbounded window.
    async fn list_runs(
        &self,
        query: &PipelineRunListQuery,
    ) -> Result<Vec<PipelineRunWithAttributionRow>, DatabaseError> {
        let name = query.pipeline_name.as_deref();
        let Some(visibility) = &query.visibility else {
            return self
                .fetch_runs(query.dataset_id, name, None, query.limit, query.offset)
                .await;
        };
        if visibility.is_empty() {
            return Ok(Vec::new());
        }
        let hex =
            |ids: &[Uuid]| -> Vec<String> { ids.iter().map(|id| uuid_hex::to_hex(*id)).collect() };
        let user_hex = hex(&visibility.user_ids);
        let dataset_hex = hex(&visibility.dataset_ids);
        let user_term = |ids: &[String]| pipeline_run::Column::UserId.is_in(ids.to_vec());
        let dataset_term = |ids: &[String]| pipeline_run::Column::DatasetId.is_in(ids.to_vec());

        if user_hex.len() + dataset_hex.len() <= self.list_bind_limit {
            let mut any = Condition::any();
            if !user_hex.is_empty() {
                any = any.add(user_term(&user_hex));
            }
            if !dataset_hex.is_empty() {
                any = any.add(dataset_term(&dataset_hex));
            }
            return self
                .fetch_runs(query.dataset_id, name, Some(any), query.limit, query.offset)
                .await;
        }

        let window = query.offset.saturating_add(query.limit);
        if window > LIST_RUNS_CHUNKED_WINDOW {
            return Err(DatabaseError::QueryError(format!(
                "pipeline-runs listing: offset + limit ({window}) exceeds \
                 {LIST_RUNS_CHUNKED_WINDOW} for a visibility set of {} ids",
                user_hex.len() + dataset_hex.len()
            )));
        }
        let per = self.list_bind_limit;
        let conditions = user_hex
            .chunks(per)
            .map(|chunk| Condition::all().add(user_term(chunk)))
            .chain(
                dataset_hex
                    .chunks(per)
                    .map(|chunk| Condition::all().add(dataset_term(chunk))),
            );
        let mut merged: std::collections::BTreeMap<Uuid, PipelineRunWithAttributionRow> =
            std::collections::BTreeMap::new();
        for condition in conditions {
            for row in self
                .fetch_runs(query.dataset_id, name, Some(condition), window, 0)
                .await?
            {
                merged.entry(row.id).or_insert(row);
            }
        }
        let mut rows: Vec<_> = merged.into_values().collect();
        // The statement's own order: `created_at DESC, id DESC`. Hex ids sort
        // like the `Uuid`s they encode (fixed width, lowercase).
        rows.sort_by_key(|row| std::cmp::Reverse((row.created_at, row.id)));
        let offset = usize::try_from(query.offset).unwrap_or(usize::MAX);
        let limit = usize::try_from(query.limit).unwrap_or(usize::MAX);
        Ok(rows.into_iter().skip(offset).take(limit).collect())
    }

    async fn list_unterminated_runs(&self) -> Result<Vec<PipelineRunRow>, DatabaseError> {
        Ok(self
            .latest_in_flight_rows()
            .await?
            .into_iter()
            .map(PipelineRun::from)
            .collect())
    }

    async fn set_payload_field(
        &self,
        run_id: Uuid,
        key: &str,
        value: serde_json::Value,
    ) -> Result<(), DatabaseError> {
        use sea_orm::sea_query::OnConflict;

        let now = Utc::now();
        let model = pipeline_run_payload_field::ActiveModel {
            pipeline_run_id: sea_orm::ActiveValue::Set(uuid_hex::to_hex(run_id)),
            key: sea_orm::ActiveValue::Set(key.to_owned()),
            // `value` is arbitrary task-published JSON (see
            // `TaskContext::publish_payload_field`) and can carry extracted
            // document text; the column is `json`, which Postgres will not
            // accept with a NUL inside. Both watchers log-and-ignore a failure
            // here, so the field would silently vanish.
            value: sea_orm::ActiveValue::Set(sanitize_json(value)),
            created_at: sea_orm::ActiveValue::Set(now),
            updated_at: sea_orm::ActiveValue::Set(now),
        };

        pipeline_run_payload_field::Entity::insert(model)
            .on_conflict(
                OnConflict::columns([
                    pipeline_run_payload_field::Column::PipelineRunId,
                    pipeline_run_payload_field::Column::Key,
                ])
                .update_columns([
                    pipeline_run_payload_field::Column::Value,
                    pipeline_run_payload_field::Column::UpdatedAt,
                ])
                .to_owned(),
            )
            .exec(self.db.as_ref())
            .await
            .map_err(|e| {
                DatabaseError::QueryError(format!("set_payload_field upsert failed: {e}"))
            })?;
        Ok(())
    }

    async fn get_payload(
        &self,
        run_id: Uuid,
    ) -> Result<serde_json::Map<String, serde_json::Value>, DatabaseError> {
        let rows = pipeline_run_payload_field::Entity::find()
            .filter(pipeline_run_payload_field::Column::PipelineRunId.eq(uuid_hex::to_hex(run_id)))
            .all(self.db.as_ref())
            .await
            .map_err(|e| DatabaseError::QueryError(format!("get_payload query failed: {e}")))?;

        Ok(rows.into_iter().map(|m| (m.key, m.value)).collect())
    }

    async fn get_pipeline_run(
        &self,
        pipeline_run_id: Uuid,
    ) -> Result<Option<PipelineRun>, DatabaseError> {
        let row = pipeline_run::Entity::find()
            .filter(pipeline_run::Column::PipelineRunId.eq(uuid_hex::to_hex(pipeline_run_id)))
            .order_by_desc(pipeline_run::Column::CreatedAt)
            .one(self.db.as_ref())
            .await
            .map_err(|e| {
                DatabaseError::QueryError(format!("get_pipeline_run query failed: {e}"))
            })?;
        Ok(row.map(PipelineRun::from))
    }

    async fn get_pipeline_run_by_dataset(
        &self,
        dataset_id: Uuid,
        pipeline_name: &str,
    ) -> Result<Option<PipelineRun>, DatabaseError> {
        // `dataset_id` is the function parameter (non-nullable `Uuid`); we
        // match the column against the hex string. Per decision 4 the column
        // is `Option<String>` post-08-01 but a literal `eq(...)` only matches
        // non-NULL rows — exactly what we want here.
        let row = pipeline_run::Entity::find()
            .filter(pipeline_run::Column::DatasetId.eq(uuid_hex::to_hex(dataset_id)))
            .filter(pipeline_run::Column::PipelineName.eq(pipeline_name))
            .order_by_desc(pipeline_run::Column::CreatedAt)
            .one(self.db.as_ref())
            .await
            .map_err(|e| {
                DatabaseError::QueryError(format!("get_pipeline_run_by_dataset query failed: {e}"))
            })?;
        Ok(row.map(PipelineRun::from))
    }

    async fn get_pipeline_runs_by_dataset(
        &self,
        dataset_id: Uuid,
    ) -> Result<Vec<PipelineRun>, DatabaseError> {
        // Fetch every row for `dataset_id`, newest first, then collapse to
        // one entry per distinct `pipeline_name` (keeping the first / newest
        // seen). Matches Python's behaviour where the helper groups by
        // pipeline_name and picks the latest row.
        let rows = pipeline_run::Entity::find()
            .filter(pipeline_run::Column::DatasetId.eq(uuid_hex::to_hex(dataset_id)))
            .order_by_desc(pipeline_run::Column::CreatedAt)
            .all(self.db.as_ref())
            .await
            .map_err(|e| {
                DatabaseError::QueryError(format!("get_pipeline_runs_by_dataset query failed: {e}"))
            })?;

        let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut out = Vec::new();
        for row in rows {
            if seen.insert(row.pipeline_name.clone()) {
                out.push(PipelineRun::from(row));
            }
        }
        Ok(out)
    }

    async fn count_runs_created_after(
        &self,
        since: chrono::DateTime<Utc>,
        dataset_id: Option<Uuid>,
        exclude_pipeline_names: &[&str],
        exclude_operations: &[Uuid],
    ) -> Result<u64, DatabaseError> {
        use sea_orm::PaginatorTrait;
        use sea_orm::sea_query::Query;

        let mut query =
            pipeline_run::Entity::find().filter(pipeline_run::Column::CreatedAt.gt(since));
        if let Some(dataset_id) = dataset_id {
            query = query.filter(pipeline_run::Column::DatasetId.eq(uuid_hex::to_hex(dataset_id)));
        }
        if !exclude_pipeline_names.is_empty() {
            query = query.filter(
                pipeline_run::Column::PipelineName
                    .is_not_in(exclude_pipeline_names.iter().copied()),
            );
        }
        if !exclude_operations.is_empty() {
            let operations: Vec<String> = exclude_operations
                .iter()
                .map(|id| uuid_hex::to_hex(*id))
                .collect();
            // The runs the operations started, by run id: a run's `STARTED`
            // row carries no parent (Python `watermarks.py:128-133`). A row
            // with a NULL `pipeline_run_id` would make `NOT IN` match nothing.
            let started_runs = Query::select()
                .column(pipeline_run::Column::PipelineRunId)
                .from(pipeline_run::Entity)
                .and_where(pipeline_run::Column::ParentOperationId.is_in(operations.clone()))
                .and_where(pipeline_run::Column::PipelineRunId.is_not_null())
                .to_owned();
            query = query
                .filter(pipeline_run::Column::PipelineRunId.is_not_in(operations))
                .filter(pipeline_run::Column::PipelineRunId.not_in_subquery(started_runs));
        }
        query.count(self.db.as_ref()).await.map_err(|e| {
            DatabaseError::QueryError(format!("count_runs_created_after query failed: {e}"))
        })
    }

    async fn latest_stamped_run(
        &self,
        dataset_id: Uuid,
        pipeline_name: &str,
        key: &str,
    ) -> Result<Option<StampedRun>, DatabaseError> {
        // The key is matched in Rust, not in SQL: SQLite and Postgres spell a
        // JSON member test differently. Rows page newest first and stop at the
        // first match, so a stage that ran recently reads one page.
        const PAGE: u64 = 64;
        let mut offset = 0;
        loop {
            let rows = pipeline_run::Entity::find()
                .filter(pipeline_run::Column::DatasetId.eq(uuid_hex::to_hex(dataset_id)))
                .filter(pipeline_run::Column::PipelineName.eq(pipeline_name))
                .filter(pipeline_run::Column::Status.eq(pipeline_run::PipelineRunStatus::Completed))
                .filter(pipeline_run::Column::RunInfo.is_not_null())
                .order_by_desc(pipeline_run::Column::CreatedAt)
                .order_by_desc(pipeline_run::Column::Id)
                .limit(PAGE)
                .offset(offset)
                .all(self.db.as_ref())
                .await
                .map_err(|e| {
                    DatabaseError::QueryError(format!("latest_stamped_run query failed: {e}"))
                })?;
            let fetched = rows.len() as u64;
            for row in rows {
                let stamp = row
                    .run_info
                    .as_ref()
                    .and_then(|info| info.get(key))
                    .filter(|stamp| stamp.is_object());
                if let Some(stamp) = stamp {
                    let pipeline_run_id =
                        uuid_hex::from_hex(&row.pipeline_run_id).map_err(|e| {
                            DatabaseError::QueryError(format!(
                                "malformed pipeline_run_id {:?}: {e}",
                                row.pipeline_run_id
                            ))
                        })?;
                    return Ok(Some(StampedRun {
                        pipeline_run_id,
                        stamp: stamp.clone(),
                    }));
                }
            }
            if fetched < PAGE {
                return Ok(None);
            }
            offset += PAGE;
        }
    }

    async fn graph_build_evidence(
        &self,
        dataset_ids: &[Uuid],
        staging_pipeline_names: &[&str],
        ignored_pipeline_names: &[&str],
    ) -> Result<GraphBuildEvidence, DatabaseError> {
        if dataset_ids.is_empty() {
            return Ok(GraphBuildEvidence::default());
        }
        let datasets: Vec<String> = dataset_ids.iter().map(|id| uuid_hex::to_hex(*id)).collect();
        let non_graph: Vec<&str> = [staging_pipeline_names, ignored_pipeline_names].concat();
        let graph_built = self
            .run_exists(&datasets, Some(PipelineRunStatus::Completed), &non_graph)
            .await?;
        let latest_build_error = self
            .latest_errored_run_info(&datasets, &non_graph)
            .await?
            .map(|run_info| run_info_error(run_info.as_ref()));
        let any_run = self
            .run_exists(&datasets, None, ignored_pipeline_names)
            .await?;
        Ok(GraphBuildEvidence {
            graph_built,
            latest_build_error,
            any_run,
        })
    }

    async fn reset_orphan_run(
        &self,
        dataset_id: Uuid,
        pipeline_name: &str,
        run_row_id: Uuid,
        reason: &str,
    ) -> Result<bool, DatabaseError> {
        // The observed row, then the latest row of *its run* (Python's
        // recovery re-reads `get_latest_pipeline_run(pipeline_run_id)`,
        // `recovery.py:102`). Not the latest row of the `(dataset, pipeline)`
        // pair: with no gate left, a newer run of the same pipeline on the
        // same dataset may have run, and finished, since this one was
        // abandoned, and keying on the pair would leave the abandoned run
        // `STARTED` forever.
        let Some(observed) = pipeline_run::Entity::find()
            .filter(pipeline_run::Column::Id.eq(uuid_hex::to_hex(run_row_id)))
            .one(self.db.as_ref())
            .await
            .map_err(|e| DatabaseError::QueryError(format!("reset_orphan_run lookup failed: {e}")))?
            .map(PipelineRun::from)
        else {
            return Ok(false);
        };
        if observed.dataset_id != Some(dataset_id) || observed.pipeline_name != pipeline_name {
            return Ok(false);
        }
        let Some(latest) = self.get_pipeline_run(observed.pipeline_run_id).await? else {
            return Ok(false);
        };

        // Scoped to the row the caller observed: a row written for the run
        // since (its own terminal row or, where `pipeline_run_id` is the
        // deterministic `uuid5(OID, "{pipeline_id}_{dataset_id}")` an HTTP
        // dispatcher mints, a newer run sharing the id) leaves nothing for
        // this call to close, and a healthy in-flight run must never be
        // marked `Errored`.
        if latest.id != run_row_id {
            return Ok(false);
        }

        if !matches!(
            latest.status,
            PipelineRunStatus::Initiated | PipelineRunStatus::Started
        ) {
            return Ok(false);
        }

        // New-row-per-transition: an `Errored` successor rather than a delete,
        // so the audit trail still shows the run started and how it ended.
        let active = pipeline_run::ActiveModel {
            id: sea_orm::ActiveValue::Set(uuid_hex::to_hex(Uuid::new_v4())),
            created_at: sea_orm::ActiveValue::Set(Utc::now()),
            status: sea_orm::ActiveValue::Set(pipeline_run::PipelineRunStatus::Errored),
            pipeline_run_id: sea_orm::ActiveValue::Set(uuid_hex::to_hex(latest.pipeline_run_id)),
            pipeline_name: sea_orm::ActiveValue::Set(latest.pipeline_name),
            pipeline_id: sea_orm::ActiveValue::Set(uuid_hex::to_hex(latest.pipeline_id)),
            dataset_id: sea_orm::ActiveValue::Set(uuid_hex::to_hex_opt(latest.dataset_id)),
            // Caller-supplied, and `run_info` is a json column whose Postgres
            // parser rejects the `\u0000` escape, so the reason is sanitized.
            // Python's ERRORED shape, `{"error": …}`.
            run_info: sea_orm::ActiveValue::Set(Some(sanitize_json(json!({"error": reason})))),
            user_id: sea_orm::ActiveValue::Set(uuid_hex::to_hex_opt(latest.user_id)),
            // Python's recovery copies the abandoned `STARTED` row's parent
            // (`recovery.py:208`), which a `STARTED` row never carries.
            parent_operation_id: sea_orm::ActiveValue::Set(None),
        };
        active.insert(self.db.as_ref()).await.map_err(|e| {
            DatabaseError::QueryError(format!("reset_orphan_run insert failed: {e}"))
        })?;

        tracing::warn!(
            dataset_id = %dataset_id,
            pipeline_name = %pipeline_name,
            run_row_id = %latest.id,
            pipeline_run_id = %latest.pipeline_run_id,
            reason,
            "retired an orphaned pipeline run on operator request"
        );
        Ok(true)
    }
}
