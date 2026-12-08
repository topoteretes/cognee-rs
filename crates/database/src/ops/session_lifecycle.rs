//! Repository implementation for `SessionLifecycleDb` (LIB-05).
//!
//! Line-for-line port of Python's
//! `cognee/modules/session_lifecycle/metrics.py` plus the three
//! aggregate queries that live inline in
//! `cognee/api/v1/sessions/routers/get_sessions_router.py` (stats /
//! cost-by-model). The trait, public domain types, and effective-status
//! semantics live in `traits::session_lifecycle_db`.
//!
//! Implementation choices:
//!   * UUIDs persist as 32-char hex (per LIB-03 / `uuid_hex.rs`); the
//!     repository converts at the boundary so the trait surface is plain
//!     `Uuid`.
//!   * `ensure_and_touch_session` and the per-model upsert in
//!     `accumulate_usage` use raw SQL `INSERT ... ON CONFLICT DO UPDATE`
//!     via `Statement::from_sql_and_values` to express the COALESCE
//!     dataset-backfill and the `WHERE status = 'running'` clause on the
//!     update — neither of which `sea_orm::sea_query::OnConflict`
//!     surfaces portably. The dialect is SQLite/Postgres-shared syntax;
//!     branching on `get_database_backend` selects the right backend
//!     marker.
//!   * The effective-status helper computes `now - threshold` in Rust
//!     and binds it as a parameter (mirrors Python at
//!     `metrics.py:281-282`), so no SQL function for elapsed time is
//!     needed and the expression is portable across SQLite / Postgres.
//!   * Duration aggregation pulls `(started_at, ended_at,
//!     last_activity_at)` rows and folds in Rust — Python does the same
//!     fallback at `get_sessions_router.py:148-158` because SQLite has
//!     no `EXTRACT(epoch ...)`.

use chrono::{DateTime, Duration, Utc};
use cognee_utils::tracing_keys::{COGNEE_DB_ROW_COUNT, COGNEE_DB_SYSTEM};
use sea_orm::{
    ColumnTrait, ConnectionTrait, DatabaseBackend, DatabaseConnection, EntityTrait,
    FromQueryResult, QueryFilter, QueryOrder, QuerySelect, Statement, Value,
};
use tracing::{Span, instrument};
use uuid::Uuid;

use crate::conversions::map_sea_err;
use crate::database_system_label;
use crate::entities::session_record;
use crate::traits::{
    CostByModelRow, SessionLifecycleDb, SessionListFilters, SessionListPage, SessionRowWithStatus,
    SessionStats, UsageKind,
};
use crate::types::DatabaseError;
use crate::uuid_hex;

/// The default abandonment threshold in seconds (30 min) — Decision 12,
/// Python's `_abandon_after_seconds` default at `metrics.py:47-52`. Callers
/// pass the configured `session.abandon_after_seconds`
/// (`SESSION_ABANDON_AFTER_SECONDS`).
pub const DEFAULT_ABANDON_AFTER_SECONDS: u64 = 1800;

/// Compute the `<` cutoff for `last_activity_at` that flips a running
/// row to `abandoned`. Centralized so callers (effective-status
/// expression in raw SQL, status-bucket query, list query) all use the
/// same wall-clock snapshot.
///
/// `abandon_after_seconds` is an unbounded setting, so the subtraction
/// saturates instead of panicking (chrono's `DateTime - TimeDelta` panics
/// out of range). It also never goes before the Unix epoch: no session was
/// active earlier, so an earlier cutoff abandons nothing more, and an
/// extreme one (chrono reaches ±262,000 years) is not a timestamp Postgres
/// can bind.
fn abandon_threshold_ts(abandon_after_seconds: u64) -> DateTime<Utc> {
    i64::try_from(abandon_after_seconds)
        .ok()
        .and_then(Duration::try_seconds)
        .and_then(|age| Utc::now().checked_sub_signed(age))
        .map_or(DateTime::UNIX_EPOCH, |ts| ts.max(DateTime::UNIX_EPOCH))
}

/// Render the `effective_status` SQL fragment used inside SELECT lists.
/// Returns the literal SQL plus the bound parameter (the cutoff
/// timestamp) so callers can splice it into larger statements.
///
/// Matches Python's `get_effective_status_sql` at
/// `cognee/modules/session_lifecycle/metrics.py:271-292`.
fn effective_status_sql_fragment(threshold: DateTime<Utc>) -> (String, Value) {
    // Both SQLite (sqlx-sqlite) and Postgres (sqlx-postgres) support
    // CASE WHEN ... THEN ... ELSE ... END; the bound timestamp is
    // dialect-portable via the `Value` enum.
    let sql =
        "CASE WHEN status = 'running' AND last_activity_at < ? THEN 'abandoned' ELSE status END"
            .to_string();
    (sql, threshold.into())
}

// ---------------------------------------------------------------------------
// ensure_and_touch_session
// ---------------------------------------------------------------------------

#[instrument(
    name = "cognee.db.relational.session_lifecycle.ensure_and_touch_session",
    level = "info",
    skip_all,
    fields(cognee.db.system = tracing::field::Empty),
    err,
)]
pub async fn ensure_and_touch_session(
    db: &DatabaseConnection,
    session_id: &str,
    user_id: Uuid,
    dataset_id: Option<Uuid>,
    agent_id: Option<&str>,
) -> Result<(), DatabaseError> {
    Span::current().record(COGNEE_DB_SYSTEM, database_system_label(db));
    let now = Utc::now();
    let backend = db.get_database_backend();

    let user_hex = uuid_hex::to_hex(user_id);
    let dataset_hex = uuid_hex::to_hex_opt(dataset_id);

    // SQLite & Postgres share `INSERT ... ON CONFLICT(...) DO UPDATE
    // SET ... WHERE ...` syntax. SeaORM's `OnConflict` doesn't expose
    // the WHERE clause on the update or COALESCE-style backfill, so we
    // hand-roll the SQL.
    //
    // The COALESCEs on dataset_id / agent_id mirror Python's `case(...)` at
    // `metrics.py:110-117`: if the existing row's value is NULL, adopt the
    // new one; otherwise keep the existing one.
    //
    // Every NOT NULL counter is listed, the embedding ones included: a
    // table Python's `create_all` made has no server defaults (its defaults
    // are client-side), so an omitted column would fail the insert.
    let sql = match backend {
        DatabaseBackend::Sqlite | DatabaseBackend::Postgres => {
            "INSERT INTO session_records (\
                session_id, user_id, dataset_id, agent_id, status, started_at, \
                last_activity_at, ended_at, tokens_in, tokens_out, \
                cost_usd, embedding_tokens, embedding_cost_usd, error_count, last_model\
             ) VALUES ($1, $2, $3, $5, 'running', $4, $4, NULL, 0, 0, 0.0, 0, 0.0, 0, NULL)\
             ON CONFLICT (session_id, user_id) DO UPDATE SET \
                last_activity_at = $4, \
                dataset_id = COALESCE(session_records.dataset_id, $3), \
                agent_id = COALESCE(session_records.agent_id, $5) \
             WHERE session_records.status = 'running'"
        }
        DatabaseBackend::MySql => {
            return Err(DatabaseError::QueryError(
                "ensure_and_touch_session: MySQL backend not supported".to_string(),
            ));
        }
    };

    db.execute(Statement::from_sql_and_values(
        backend,
        sql,
        [
            session_id.into(),
            user_hex.into(),
            Value::from(dataset_hex),
            now.into(),
            Value::from(agent_id.map(str::to_string)),
        ],
    ))
    .await
    .map_err(map_sea_err)?;
    Ok(())
}

// ---------------------------------------------------------------------------
// set_session_agent
// ---------------------------------------------------------------------------

/// Fill-if-null agent attribution. Mirrors Python's `set_session_agent`
/// (`metrics.py:149-176`): the `agent_id IS NULL` gate makes the first
/// writer win, and a missing row matches nothing, so it stays missing.
#[instrument(
    name = "cognee.db.relational.session_lifecycle.set_session_agent",
    level = "info",
    skip_all,
    fields(cognee.db.system = tracing::field::Empty),
    err,
)]
pub async fn set_session_agent(
    db: &DatabaseConnection,
    session_id: &str,
    user_id: Uuid,
    agent_id: &str,
) -> Result<(), DatabaseError> {
    Span::current().record(COGNEE_DB_SYSTEM, database_system_label(db));
    let backend = db.get_database_backend();
    db.execute(Statement::from_sql_and_values(
        backend,
        "UPDATE session_records SET agent_id = $1 \
         WHERE session_id = $2 AND user_id = $3 AND agent_id IS NULL",
        [
            Value::from(agent_id.to_string()),
            Value::from(session_id.to_string()),
            Value::from(uuid_hex::to_hex(user_id)),
        ],
    ))
    .await
    .map_err(map_sea_err)?;
    Ok(())
}

// ---------------------------------------------------------------------------
// accumulate_usage
// ---------------------------------------------------------------------------

/// `delta` as the `INTEGER` the counter columns hold (i32 in the SeaORM
/// model); a delta past ~2.1B is a caller error.
fn integer_delta(delta: i64, column: &str) -> Result<i32, DatabaseError> {
    i32::try_from(delta).map_err(|_| {
        DatabaseError::QueryError(format!("accumulate_usage: {column} delta overflows i32"))
    })
}

// Argument list mirrors Python's `accumulate_usage` keyword arguments at
// `cognee/modules/session_lifecycle/metrics.py:179-191` for line-for-line
// parity; introducing a struct just to silence clippy would diverge from
// the reference shape without adding value.
#[allow(clippy::too_many_arguments)]
#[instrument(
    name = "cognee.db.relational.session_lifecycle.accumulate_usage",
    level = "info",
    skip_all,
    fields(cognee.db.system = tracing::field::Empty),
    err,
)]
pub async fn accumulate_usage(
    db: &DatabaseConnection,
    session_id: &str,
    user_id: Uuid,
    model: Option<&str>,
    tokens_in: i64,
    tokens_out: i64,
    cost_usd: f64,
    embedding_tokens: i64,
    embedding_cost_usd: f64,
    kind: UsageKind,
    errored: bool,
) -> Result<(), DatabaseError> {
    Span::current().record(COGNEE_DB_SYSTEM, database_system_label(db));
    // The no-op shortcut from Python `metrics.py:203-212`: nothing to
    // credit (LLM or embedding), no error to count, no model to remember.
    if tokens_in == 0
        && tokens_out == 0
        && cost_usd == 0.0
        && embedding_tokens == 0
        && embedding_cost_usd == 0.0
        && !errored
        && model.is_none()
    {
        return Ok(());
    }
    // Python tests `if model`, so an empty model name counts as none past
    // the shortcut.
    let model = model.filter(|m| !m.is_empty());

    let backend = db.get_database_backend();
    let user_hex = uuid_hex::to_hex(user_id);

    // Step 1: gated UPDATE on session_records. We build the SET clause
    // dynamically because Python only includes columns that change.
    //
    // The `WHERE status = 'running'` gate keeps terminal sessions
    // frozen so a late straggler can't resurrect or distort them
    // (Python `metrics.py:235-245`).
    let mut set_parts: Vec<String> = Vec::new();
    let mut params: Vec<Value> = Vec::new();

    let mut push_inc = |col: &str, delta: Value| {
        params.push(delta);
        set_parts.push(format!("{col} = {col} + ${}", params.len()));
    };

    if tokens_in != 0 {
        push_inc("tokens_in", integer_delta(tokens_in, "tokens_in")?.into());
    }
    if tokens_out != 0 {
        push_inc(
            "tokens_out",
            integer_delta(tokens_out, "tokens_out")?.into(),
        );
    }
    if cost_usd != 0.0 {
        push_inc("cost_usd", cost_usd.into());
    }
    // Embedding usage has columns of its own and never reaches the LLM
    // counters above (Python `metrics.py:226-229`).
    if embedding_tokens != 0 {
        push_inc(
            "embedding_tokens",
            integer_delta(embedding_tokens, "embedding_tokens")?.into(),
        );
    }
    if embedding_cost_usd != 0.0 {
        push_inc("embedding_cost_usd", embedding_cost_usd.into());
    }
    if errored {
        push_inc("error_count", 1_i32.into());
    }
    // Only an LLM is the session's model; an embedding model never
    // overwrites it (Python `metrics.py:232-233`).
    if let Some(m) = model
        && kind == UsageKind::Llm
    {
        params.push(Value::from(m.to_string()));
        set_parts.push(format!("last_model = ${}", params.len()));
    }

    if !set_parts.is_empty() {
        // Append WHERE bindings.
        params.push(Value::from(session_id.to_string()));
        let where_session_idx = params.len();
        params.push(Value::from(user_hex.clone()));
        let where_user_idx = params.len();

        let sql = format!(
            "UPDATE session_records SET {set_clause} \
             WHERE session_id = ${where_session_idx} AND user_id = ${where_user_idx} \
             AND status = 'running'",
            set_clause = set_parts.join(", "),
        );

        db.execute(Statement::from_sql_and_values(backend, sql, params))
            .await
            .map_err(map_sea_err)?;
    }

    // An embedding model's own row counts its input tokens and cost in the
    // ordinary columns (Python `metrics.py:248-251`). Python also tags the
    // row with `kind`; `session_model_usage.kind` is not in this schema yet
    // and lands with session usage tracking (SDK-2019).
    let (model_tokens_in, model_tokens_out, model_cost_usd) = match kind {
        UsageKind::Llm => (tokens_in, tokens_out, cost_usd),
        UsageKind::Embedding => (embedding_tokens, 0, embedding_cost_usd),
    };

    // Step 2: per-model upsert. Only when there's actual usage to
    // credit (Python `metrics.py:254`). Errored-only or model-only
    // calls don't touch session_model_usage.
    if let Some(m) = model
        && (model_tokens_in != 0 || model_tokens_out != 0 || model_cost_usd != 0.0)
    {
        let now = Utc::now();
        let ti = integer_delta(model_tokens_in, "tokens_in")?;
        let to = integer_delta(model_tokens_out, "tokens_out")?;

        let sql = match backend {
            DatabaseBackend::Sqlite | DatabaseBackend::Postgres => {
                "INSERT INTO session_model_usage (\
                    session_id, user_id, model, tokens_in, tokens_out, cost_usd, updated_at\
                 ) VALUES ($1, $2, $3, $4, $5, $6, $7)\
                 ON CONFLICT (session_id, user_id, model) DO UPDATE SET \
                    tokens_in = session_model_usage.tokens_in + $4, \
                    tokens_out = session_model_usage.tokens_out + $5, \
                    cost_usd = session_model_usage.cost_usd + $6, \
                    updated_at = $7"
            }
            DatabaseBackend::MySql => {
                return Err(DatabaseError::QueryError(
                    "accumulate_usage: MySQL backend not supported".to_string(),
                ));
            }
        };

        db.execute(Statement::from_sql_and_values(
            backend,
            sql,
            [
                Value::from(session_id.to_string()),
                Value::from(user_hex.clone()),
                Value::from(m.to_string()),
                Value::from(ti),
                Value::from(to),
                Value::from(model_cost_usd),
                Value::from(now),
            ],
        ))
        .await
        .map_err(map_sea_err)?;
    }

    Ok(())
}

/// Every `session_records` row for `session_id` the caller may see: its own
/// (`user_id == caller`) or one whose dataset is in `permitted_dataset_ids`.
/// An empty permitted set leaves only the caller's own rows. Mirrors Python
/// `metrics.py:315-324` and the `visible` filter of `recall.py:231-234`.
/// Rows come back in the database's order, as Python's unordered `select`.
async fn visible_session_rows(
    db: &DatabaseConnection,
    session_id: &str,
    caller_hex: &str,
    permitted_dataset_ids: &[Uuid],
) -> Result<Vec<session_record::Model>, DatabaseError> {
    let mut query =
        session_record::Entity::find().filter(session_record::Column::SessionId.eq(session_id));

    if permitted_dataset_ids.is_empty() {
        query = query.filter(session_record::Column::UserId.eq(caller_hex));
    } else {
        let permitted_hex: Vec<String> = permitted_dataset_ids
            .iter()
            .map(|u| uuid_hex::to_hex(*u))
            .collect();
        // user_id == :u OR dataset_id IN :permitted
        let cond = sea_orm::Condition::any()
            .add(session_record::Column::UserId.eq(caller_hex))
            .add(session_record::Column::DatasetId.is_in(permitted_hex));
        query = query.filter(cond);
    }

    query.all(db).await.map_err(map_sea_err)
}

// ---------------------------------------------------------------------------
// get_session_row
// ---------------------------------------------------------------------------

#[instrument(
    name = "cognee.db.relational.session_lifecycle.get_session_row",
    level = "info",
    skip_all,
    fields(
        cognee.db.system = tracing::field::Empty,
        cognee.db.row_count = tracing::field::Empty,
    ),
    err,
)]
pub async fn get_session_row(
    db: &DatabaseConnection,
    session_id: &str,
    user_id: Uuid,
    permitted_dataset_ids: &[Uuid],
    prefer_other_owner: bool,
    abandon_after_seconds: u64,
) -> Result<Option<SessionRowWithStatus>, DatabaseError> {
    Span::current().record(COGNEE_DB_SYSTEM, database_system_label(db));
    let user_hex = uuid_hex::to_hex(user_id);
    let rows = visible_session_rows(db, session_id, &user_hex, permitted_dataset_ids).await?;
    if rows.is_empty() {
        Span::current().record(COGNEE_DB_ROW_COUNT, 0i64);
        return Ok(None);
    }

    // prefer_other_owner: when multiple rows match the visibility OR,
    // return one whose owner is NOT the caller. Python `metrics.py:329-332`.
    let chosen = if prefer_other_owner {
        rows.iter()
            .find(|r| r.user_id != user_hex)
            .cloned()
            .unwrap_or_else(|| rows[0].clone())
    } else {
        rows[0].clone()
    };

    let threshold = abandon_threshold_ts(abandon_after_seconds);
    let effective = compute_effective_status(&chosen, threshold);
    Span::current().record(COGNEE_DB_ROW_COUNT, 1i64);
    Ok(Some(SessionRowWithStatus {
        record: chosen,
        effective_status: effective,
    }))
}

// ---------------------------------------------------------------------------
// resolve_session_cache_owner
// ---------------------------------------------------------------------------

#[instrument(
    name = "cognee.db.relational.session_lifecycle.resolve_session_cache_owner",
    level = "info",
    skip_all,
    fields(
        cognee.db.system = tracing::field::Empty,
        cognee.db.row_count = tracing::field::Empty,
    ),
    err,
)]
pub async fn resolve_session_cache_owner(
    db: &DatabaseConnection,
    session_id: &str,
    caller: Uuid,
    permitted_dataset_ids: &[Uuid],
) -> Result<Option<Uuid>, DatabaseError> {
    Span::current().record(COGNEE_DB_SYSTEM, database_system_label(db));
    let caller_hex = uuid_hex::to_hex(caller);
    let visible = visible_session_rows(db, session_id, &caller_hex, permitted_dataset_ids).await?;
    Span::current().record(COGNEE_DB_ROW_COUNT, visible.len() as i64);

    let Some(chosen) = pick_session_cache_owner(&visible, &caller_hex) else {
        return Ok(None);
    };
    uuid_hex::from_hex(&chosen.user_id).map(Some).map_err(|e| {
        DatabaseError::QueryError(format!(
            "session_records.user_id {:?} is not a UUID: {e}",
            chosen.user_id
        ))
    })
}

/// Python `_resolve_session_cache_user_id`'s choice among the visible rows
/// (`recall.py:239-247`): rows with a `dataset_id` (written through the proper
/// path, so they hold the cache content) form the pool, or every visible row
/// when none has one; within the pool, the first row the caller does **not**
/// own (the session's active writer, e.g. an agent) wins, else the first row.
fn pick_session_cache_owner<'a>(
    visible: &'a [session_record::Model],
    caller_hex: &str,
) -> Option<&'a session_record::Model> {
    let with_dataset: Vec<&session_record::Model> =
        visible.iter().filter(|r| r.dataset_id.is_some()).collect();
    let pool: Vec<&session_record::Model> = if with_dataset.is_empty() {
        visible.iter().collect()
    } else {
        with_dataset
    };
    pool.iter()
        .find(|r| r.user_id != caller_hex)
        .or_else(|| pool.first())
        .copied()
}

// ---------------------------------------------------------------------------
// unused_guidance_cutoff
// ---------------------------------------------------------------------------

#[instrument(
    name = "cognee.db.relational.session_lifecycle.unused_guidance_cutoff",
    level = "info",
    skip_all,
    fields(
        cognee.db.system = tracing::field::Empty,
        cognee.db.row_count = tracing::field::Empty,
    ),
    err,
)]
pub async fn unused_guidance_cutoff(
    db: &DatabaseConnection,
    user_id: Uuid,
    session_id: &str,
    sessions: u64,
) -> Result<Option<DateTime<Utc>>, DatabaseError> {
    Span::current().record(COGNEE_DB_SYSTEM, database_system_label(db));
    let user_hex = uuid_hex::to_hex(user_id);
    let record = session_record::Entity::find()
        .filter(session_record::Column::UserId.eq(user_hex.as_str()))
        .filter(session_record::Column::SessionId.eq(session_id))
        .one(db)
        .await
        .map_err(map_sea_err)?;
    let Some(dataset_hex) = record.and_then(|record| record.dataset_id) else {
        Span::current().record(COGNEE_DB_ROW_COUNT, 0i64);
        return Ok(None);
    };
    // Python's `max(1, count)` and `.offset(count - 1)`: the Nth newest.
    let offset = sessions.max(1) - 1;
    let cutoff = session_record::Entity::find()
        .filter(session_record::Column::UserId.eq(user_hex.as_str()))
        .filter(session_record::Column::DatasetId.eq(dataset_hex))
        .filter(session_record::Column::SessionId.ne(session_id))
        .order_by_desc(session_record::Column::StartedAt)
        .offset(offset)
        .limit(1)
        .one(db)
        .await
        .map_err(map_sea_err)?;
    Span::current().record(COGNEE_DB_ROW_COUNT, i64::from(cutoff.is_some()));
    Ok(cutoff.map(|row| row.started_at))
}

/// Python `get_effective_status_sql` evaluated in Rust for a single row.
fn compute_effective_status(row: &session_record::Model, threshold: DateTime<Utc>) -> String {
    if row.status == "running" && row.last_activity_at < threshold {
        "abandoned".to_string()
    } else {
        row.status.clone()
    }
}

// ---------------------------------------------------------------------------
// list_session_rows
// ---------------------------------------------------------------------------

/// Map an `order_by` string to a real column. Anything unrecognized
/// falls back to `last_activity_at` (Python `metrics.py:415-423`).
fn sortable_column(order_by: &str) -> &'static str {
    match order_by {
        "started_at" => "started_at",
        "ended_at" => "ended_at",
        "cost_usd" => "cost_usd",
        "tokens_in" => "tokens_in",
        "tokens_out" => "tokens_out",
        // "last_activity_at" or anything else
        _ => "last_activity_at",
    }
}

#[derive(Debug, FromQueryResult)]
struct ListRow {
    session_id: String,
    user_id: String,
    dataset_id: Option<String>,
    agent_id: Option<String>,
    status: String,
    started_at: DateTime<Utc>,
    last_activity_at: DateTime<Utc>,
    ended_at: Option<DateTime<Utc>>,
    tokens_in: i32,
    tokens_out: i32,
    cost_usd: f64,
    embedding_tokens: i32,
    embedding_cost_usd: f64,
    error_count: i32,
    last_model: Option<String>,
    effective_status: String,
}

#[derive(Debug, FromQueryResult)]
struct CountRow {
    n: i64,
}

#[instrument(
    name = "cognee.db.relational.session_lifecycle.list_session_rows",
    level = "info",
    skip_all,
    fields(
        cognee.db.system = tracing::field::Empty,
        cognee.db.row_count = tracing::field::Empty,
    ),
    err,
)]
pub async fn list_session_rows(
    db: &DatabaseConnection,
    filters: SessionListFilters,
) -> Result<SessionListPage, DatabaseError> {
    Span::current().record(COGNEE_DB_SYSTEM, database_system_label(db));
    let backend = db.get_database_backend();
    let threshold = abandon_threshold_ts(filters.abandon_after_seconds);
    let (eff_sql, eff_param) = effective_status_sql_fragment(threshold);
    let user_hex = uuid_hex::to_hex(filters.user_id);

    // ---- Build WHERE clause ----------------------------------------------
    // We track parameter index so we can splice the effective-status
    // fragment plus user-supplied filter values in order.
    //
    // The `eff_param` is bound *only* when `status_filter` is set; the
    // SELECT list always references it though, so when listing without
    // a status filter we still need the bound value at SELECT time.
    let mut where_parts: Vec<String> = Vec::new();
    let mut where_params: Vec<Value> = Vec::new();

    // visibility predicate
    if filters.permitted_dataset_ids.is_empty() {
        where_parts.push("user_id = ?".to_string());
        where_params.push(Value::from(user_hex.clone()));
    } else {
        let mut placeholders = Vec::with_capacity(filters.permitted_dataset_ids.len());
        let mut perm_params: Vec<Value> = Vec::with_capacity(filters.permitted_dataset_ids.len());
        for ds in &filters.permitted_dataset_ids {
            placeholders.push("?");
            perm_params.push(Value::from(uuid_hex::to_hex(*ds)));
        }
        where_parts.push(format!(
            "(user_id = ? OR dataset_id IN ({}))",
            placeholders.join(", ")
        ));
        where_params.push(Value::from(user_hex.clone()));
        where_params.extend(perm_params);
    }

    if let Some(since) = filters.since {
        where_parts.push("last_activity_at >= ?".to_string());
        where_params.push(Value::from(since));
    }

    if let Some(ref status_filter) = filters.status_filter {
        // The effective-status SQL fragment binds the threshold timestamp.
        where_parts.push(format!("({eff_sql}) = ?"));
        where_params.push(eff_param.clone());
        where_params.push(Value::from(status_filter.clone()));
    }

    let where_clause = if where_parts.is_empty() {
        String::new()
    } else {
        format!("WHERE {}", where_parts.join(" AND "))
    };

    // ---- Count query -----------------------------------------------------
    let count_sql = format!("SELECT COUNT(*) AS n FROM session_records {where_clause}");
    let count_row = CountRow::find_by_statement(Statement::from_sql_and_values(
        backend,
        &count_sql,
        where_params.clone(),
    ))
    .one(db)
    .await
    .map_err(map_sea_err)?;
    let total = count_row.map(|r| r.n).unwrap_or(0);

    // ---- Page query ------------------------------------------------------
    let sort_col = sortable_column(&filters.order_by);
    let direction = if filters.descending { "DESC" } else { "ASC" };

    // SELECT must always bind the effective-status threshold. Build
    // params in the order: SELECT params, WHERE params, LIMIT/OFFSET.
    let mut page_params: Vec<Value> = Vec::with_capacity(where_params.len() + 3);
    page_params.push(eff_param.clone()); // for the SELECT list expression
    page_params.extend(where_params);

    let page_sql = format!(
        "SELECT session_id, user_id, dataset_id, agent_id, status, started_at, \
                last_activity_at, ended_at, tokens_in, tokens_out, cost_usd, \
                embedding_tokens, embedding_cost_usd, error_count, last_model, \
                ({eff_sql}) AS effective_status \
         FROM session_records {where_clause} \
         ORDER BY {sort_col} {direction} \
         LIMIT ? OFFSET ?"
    );
    page_params.push(Value::from(i64::from(filters.limit)));
    page_params.push(Value::from(i64::from(filters.offset)));

    let raw_rows = ListRow::find_by_statement(Statement::from_sql_and_values(
        backend,
        &page_sql,
        page_params,
    ))
    .all(db)
    .await
    .map_err(map_sea_err)?;

    let sessions: Vec<SessionRowWithStatus> = raw_rows
        .into_iter()
        .map(|r| SessionRowWithStatus {
            record: session_record::Model {
                session_id: r.session_id,
                user_id: r.user_id,
                dataset_id: r.dataset_id,
                agent_id: r.agent_id,
                status: r.status,
                started_at: r.started_at,
                last_activity_at: r.last_activity_at,
                ended_at: r.ended_at,
                tokens_in: r.tokens_in,
                tokens_out: r.tokens_out,
                cost_usd: r.cost_usd,
                embedding_tokens: r.embedding_tokens,
                embedding_cost_usd: r.embedding_cost_usd,
                error_count: r.error_count,
                last_model: r.last_model,
            },
            effective_status: r.effective_status,
        })
        .collect();

    Span::current().record(COGNEE_DB_ROW_COUNT, sessions.len() as i64);
    Ok(SessionListPage {
        sessions,
        total,
        limit: filters.limit,
        offset: filters.offset,
    })
}

// ---------------------------------------------------------------------------
// list_recent_session_ids_for_dataset
// ---------------------------------------------------------------------------

/// `text` with the LIKE wildcards `%` and `_` and the escape character `\`
/// itself escaped by `\`, for a pattern used with `ESCAPE '\'` — the
/// `autoescape=True` of Python's `endswith`. Without it the `_` of
/// `_{dataset_id}` would match any single character.
fn escape_like(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    for c in text.chars() {
        if matches!(c, '\\' | '%' | '_') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

#[derive(Debug, FromQueryResult)]
struct SessionIdRow {
    session_id: String,
}

#[instrument(
    name = "cognee.db.relational.session_lifecycle.list_recent_session_ids_for_dataset",
    level = "info",
    skip_all,
    fields(
        cognee.db.system = tracing::field::Empty,
        cognee.db.row_count = tracing::field::Empty,
    ),
    err,
)]
pub async fn list_recent_session_ids_for_dataset(
    db: &DatabaseConnection,
    user_id: Uuid,
    dataset_id: Option<Uuid>,
    limit: u32,
) -> Result<Vec<String>, DatabaseError> {
    Span::current().record(COGNEE_DB_SYSTEM, database_system_label(db));
    let backend = db.get_database_backend();
    let mut params: Vec<Value> = vec![Value::from(uuid_hex::to_hex(user_id))];
    let dataset_clause = match dataset_id {
        Some(dataset_id) => {
            params.push(Value::from(uuid_hex::to_hex(dataset_id)));
            params.push(Value::from(format!(
                "%{}",
                escape_like(&format!("_{dataset_id}"))
            )));
            "AND (dataset_id = $2 OR session_id LIKE $3 ESCAPE '\\') "
        }
        None => "",
    };
    let limit_param = params.len() + 1;
    params.push(Value::from(i64::from(limit)));
    let sql = format!(
        "SELECT session_id FROM session_records \
         WHERE user_id = $1 {dataset_clause}\
         ORDER BY last_activity_at DESC, session_id ASC \
         LIMIT ${limit_param}"
    );
    let rows =
        SessionIdRow::find_by_statement(Statement::from_sql_and_values(backend, &sql, params))
            .all(db)
            .await
            .map_err(map_sea_err)?;
    Span::current().record(COGNEE_DB_ROW_COUNT, rows.len() as i64);
    Ok(rows.into_iter().map(|row| row.session_id).collect())
}

// ---------------------------------------------------------------------------
// aggregate_stats
// ---------------------------------------------------------------------------

#[derive(Debug, FromQueryResult)]
struct TotalsRow {
    sessions: i64,
    tokens_in: i64,
    tokens_out: i64,
    cost_usd: f64,
}

#[derive(Debug, FromQueryResult)]
struct DurRow {
    started_at: Option<DateTime<Utc>>,
    last_activity_at: Option<DateTime<Utc>>,
    ended_at: Option<DateTime<Utc>>,
}

#[derive(Debug, FromQueryResult)]
struct StatusBucketRow {
    s: String,
    c: i64,
}

#[instrument(
    name = "cognee.db.relational.session_lifecycle.aggregate_stats",
    level = "info",
    skip_all,
    fields(cognee.db.system = tracing::field::Empty),
    err,
)]
pub async fn aggregate_stats(
    db: &DatabaseConnection,
    user_id: Uuid,
    permitted_dataset_ids: &[Uuid],
    since: Option<DateTime<Utc>>,
    abandon_after_seconds: u64,
) -> Result<SessionStats, DatabaseError> {
    Span::current().record(COGNEE_DB_SYSTEM, database_system_label(db));
    let backend = db.get_database_backend();
    let user_hex = uuid_hex::to_hex(user_id);

    // Shared visibility / since predicate. The same WHERE clause is
    // reused across totals / duration / status-bucket queries — Python
    // builds it once at `get_sessions_router.py:124-131` and reuses.
    let mut where_parts: Vec<String> = Vec::new();
    let mut base_params: Vec<Value> = Vec::new();

    if permitted_dataset_ids.is_empty() {
        where_parts.push("user_id = ?".to_string());
        base_params.push(Value::from(user_hex.clone()));
    } else {
        let mut placeholders = Vec::with_capacity(permitted_dataset_ids.len());
        let mut perm_params: Vec<Value> = Vec::with_capacity(permitted_dataset_ids.len());
        for ds in permitted_dataset_ids {
            placeholders.push("?");
            perm_params.push(Value::from(uuid_hex::to_hex(*ds)));
        }
        where_parts.push(format!(
            "(user_id = ? OR dataset_id IN ({}))",
            placeholders.join(", ")
        ));
        base_params.push(Value::from(user_hex.clone()));
        base_params.extend(perm_params);
    }
    if let Some(s) = since {
        where_parts.push("last_activity_at >= ?".to_string());
        base_params.push(Value::from(s));
    }
    let where_clause = if where_parts.is_empty() {
        String::new()
    } else {
        format!("WHERE {}", where_parts.join(" AND "))
    };

    // ---- (a) Totals ------------------------------------------------------
    let totals_sql = format!(
        "SELECT COUNT(*) AS sessions, \
                COALESCE(SUM(tokens_in), 0) AS tokens_in, \
                COALESCE(SUM(tokens_out), 0) AS tokens_out, \
                COALESCE(SUM(cost_usd), 0.0) AS cost_usd \
         FROM session_records {where_clause}"
    );
    let totals = TotalsRow::find_by_statement(Statement::from_sql_and_values(
        backend,
        &totals_sql,
        base_params.clone(),
    ))
    .one(db)
    .await
    .map_err(map_sea_err)?
    .unwrap_or(TotalsRow {
        sessions: 0,
        tokens_in: 0,
        tokens_out: 0,
        cost_usd: 0.0,
    });

    // ---- (b) Duration ---------------------------------------------------
    // SQLite has no `EXTRACT(epoch FROM ...)`. Python falls back to
    // loading `(started, ended, last_activity)` rows and folding in
    // Python (`get_sessions_router.py:142-159`); we mirror that
    // exactly for cross-backend portability.
    let dur_sql = format!(
        "SELECT started_at, last_activity_at, ended_at \
         FROM session_records {where_clause}"
    );
    let dur_rows = DurRow::find_by_statement(Statement::from_sql_and_values(
        backend,
        &dur_sql,
        base_params.clone(),
    ))
    .all(db)
    .await
    .map_err(map_sea_err)?;

    let mut total_seconds: f64 = 0.0;
    let mut session_count: i64 = 0;
    for row in &dur_rows {
        let Some(started) = row.started_at else {
            continue;
        };
        let end = row.ended_at.or(row.last_activity_at);
        let Some(end) = end else { continue };
        let delta = (end - started).num_milliseconds() as f64 / 1000.0;
        total_seconds += delta.max(0.0);
        session_count += 1;
    }
    let avg_seconds = if session_count > 0 {
        total_seconds / session_count as f64
    } else {
        0.0
    };

    // ---- (c) Status buckets ---------------------------------------------
    let threshold = abandon_threshold_ts(abandon_after_seconds);
    let (eff_sql, eff_param) = effective_status_sql_fragment(threshold);
    // SELECT params: eff_param first, then base_params (where).
    let mut bucket_params: Vec<Value> = Vec::with_capacity(base_params.len() + 1);
    bucket_params.push(eff_param);
    bucket_params.extend(base_params.clone());

    let bucket_sql = format!(
        "SELECT ({eff_sql}) AS s, COUNT(*) AS c \
         FROM session_records {where_clause} \
         GROUP BY s"
    );
    let buckets = StatusBucketRow::find_by_statement(Statement::from_sql_and_values(
        backend,
        &bucket_sql,
        bucket_params,
    ))
    .all(db)
    .await
    .map_err(map_sea_err)?;

    let mut completed: i64 = 0;
    let mut failed: i64 = 0;
    let mut abandoned: i64 = 0;
    let mut running: i64 = 0;
    for b in &buckets {
        match b.s.as_str() {
            "completed" => completed = b.c,
            "failed" => failed = b.c,
            "abandoned" => abandoned = b.c,
            "running" => running = b.c,
            _ => {}
        }
    }
    let decided = completed + failed + abandoned;
    let success_rate = if decided > 0 {
        completed as f64 / decided as f64
    } else {
        1.0
    };

    let sessions_count = totals.sessions;
    let avg_spend = if sessions_count > 0 {
        totals.cost_usd / sessions_count as f64
    } else {
        0.0
    };

    Ok(SessionStats {
        sessions: sessions_count,
        total_spend_usd: totals.cost_usd,
        avg_spend_per_session_usd: avg_spend,
        tokens_in: totals.tokens_in,
        tokens_out: totals.tokens_out,
        tokens_total: totals.tokens_in + totals.tokens_out,
        agent_time_s: total_seconds,
        avg_session_s: avg_seconds,
        success_rate,
        completed,
        failed,
        abandoned,
        running,
    })
}

// ---------------------------------------------------------------------------
// cost_by_model
// ---------------------------------------------------------------------------

#[derive(Debug, FromQueryResult)]
struct CostRow {
    model: Option<String>,
    session_count: i64,
    cost_usd: f64,
    tokens_in: i64,
    tokens_out: i64,
}

#[instrument(
    name = "cognee.db.relational.session_lifecycle.cost_by_model",
    level = "info",
    skip_all,
    fields(
        cognee.db.system = tracing::field::Empty,
        cognee.db.row_count = tracing::field::Empty,
    ),
    err,
)]
pub async fn cost_by_model(
    db: &DatabaseConnection,
    user_id: Uuid,
    permitted_dataset_ids: &[Uuid],
    since: Option<DateTime<Utc>>,
) -> Result<Vec<CostByModelRow>, DatabaseError> {
    Span::current().record(COGNEE_DB_SYSTEM, database_system_label(db));
    let backend = db.get_database_backend();
    let user_hex = uuid_hex::to_hex(user_id);

    let mut where_parts: Vec<String> = Vec::new();
    let mut params: Vec<Value> = Vec::new();

    if permitted_dataset_ids.is_empty() {
        where_parts.push("sr.user_id = ?".to_string());
        params.push(Value::from(user_hex.clone()));
    } else {
        let mut placeholders = Vec::with_capacity(permitted_dataset_ids.len());
        let mut perm_params: Vec<Value> = Vec::with_capacity(permitted_dataset_ids.len());
        for ds in permitted_dataset_ids {
            placeholders.push("?");
            perm_params.push(Value::from(uuid_hex::to_hex(*ds)));
        }
        where_parts.push(format!(
            "(sr.user_id = ? OR sr.dataset_id IN ({}))",
            placeholders.join(", ")
        ));
        params.push(Value::from(user_hex.clone()));
        params.extend(perm_params);
    }
    if let Some(s) = since {
        where_parts.push("sr.last_activity_at >= ?".to_string());
        params.push(Value::from(s));
    }
    let where_clause = if where_parts.is_empty() {
        String::new()
    } else {
        format!("WHERE {}", where_parts.join(" AND "))
    };

    // COUNT(DISTINCT smu.session_id) — not raw row count — matches
    // `get_sessions_router.py:220`. ORDER BY total cost descending.
    let sql = format!(
        "SELECT smu.model AS model, \
                COUNT(DISTINCT smu.session_id) AS session_count, \
                COALESCE(SUM(smu.cost_usd), 0.0) AS cost_usd, \
                COALESCE(SUM(smu.tokens_in), 0) AS tokens_in, \
                COALESCE(SUM(smu.tokens_out), 0) AS tokens_out \
         FROM session_model_usage smu \
         JOIN session_records sr ON smu.session_id = sr.session_id \
                                 AND smu.user_id = sr.user_id \
         {where_clause} \
         GROUP BY smu.model \
         ORDER BY SUM(smu.cost_usd) DESC"
    );

    let rows = CostRow::find_by_statement(Statement::from_sql_and_values(backend, &sql, params))
        .all(db)
        .await
        .map_err(map_sea_err)?;

    let result: Vec<CostByModelRow> = rows
        .into_iter()
        .map(|r| CostByModelRow {
            model: r.model.unwrap_or_else(|| "unknown".to_string()),
            session_count: r.session_count,
            cost_usd: r.cost_usd,
            tokens_in: r.tokens_in,
            tokens_out: r.tokens_out,
        })
        .collect();
    Span::current().record(COGNEE_DB_ROW_COUNT, result.len() as i64);
    Ok(result)
}

// ---------------------------------------------------------------------------
// Trait impl on DatabaseConnection
// ---------------------------------------------------------------------------

#[async_trait::async_trait]
impl SessionLifecycleDb for DatabaseConnection {
    async fn ensure_and_touch_session(
        &self,
        session_id: &str,
        user_id: Uuid,
        dataset_id: Option<Uuid>,
        agent_id: Option<&str>,
    ) -> Result<(), DatabaseError> {
        ensure_and_touch_session(self, session_id, user_id, dataset_id, agent_id).await
    }

    async fn set_session_agent(
        &self,
        session_id: &str,
        user_id: Uuid,
        agent_id: &str,
    ) -> Result<(), DatabaseError> {
        set_session_agent(self, session_id, user_id, agent_id).await
    }

    async fn accumulate_usage(
        &self,
        session_id: &str,
        user_id: Uuid,
        model: Option<&str>,
        tokens_in: i64,
        tokens_out: i64,
        cost_usd: f64,
        embedding_tokens: i64,
        embedding_cost_usd: f64,
        kind: UsageKind,
        errored: bool,
    ) -> Result<(), DatabaseError> {
        accumulate_usage(
            self,
            session_id,
            user_id,
            model,
            tokens_in,
            tokens_out,
            cost_usd,
            embedding_tokens,
            embedding_cost_usd,
            kind,
            errored,
        )
        .await
    }

    async fn get_session_row(
        &self,
        session_id: &str,
        user_id: Uuid,
        permitted_dataset_ids: &[Uuid],
        prefer_other_owner: bool,
        abandon_after_seconds: u64,
    ) -> Result<Option<SessionRowWithStatus>, DatabaseError> {
        get_session_row(
            self,
            session_id,
            user_id,
            permitted_dataset_ids,
            prefer_other_owner,
            abandon_after_seconds,
        )
        .await
    }

    async fn resolve_session_cache_owner(
        &self,
        session_id: &str,
        caller: Uuid,
        permitted_dataset_ids: &[Uuid],
    ) -> Result<Option<Uuid>, DatabaseError> {
        resolve_session_cache_owner(self, session_id, caller, permitted_dataset_ids).await
    }

    async fn unused_guidance_cutoff(
        &self,
        user_id: Uuid,
        session_id: &str,
        sessions: u64,
    ) -> Result<Option<DateTime<Utc>>, DatabaseError> {
        unused_guidance_cutoff(self, user_id, session_id, sessions).await
    }

    async fn list_session_rows(
        &self,
        filters: SessionListFilters,
    ) -> Result<SessionListPage, DatabaseError> {
        list_session_rows(self, filters).await
    }

    async fn list_recent_session_ids_for_dataset(
        &self,
        user_id: Uuid,
        dataset_id: Option<Uuid>,
        limit: u32,
    ) -> Result<Vec<String>, DatabaseError> {
        list_recent_session_ids_for_dataset(self, user_id, dataset_id, limit).await
    }

    async fn aggregate_stats(
        &self,
        user_id: Uuid,
        permitted_dataset_ids: &[Uuid],
        since: Option<DateTime<Utc>>,
        abandon_after_seconds: u64,
    ) -> Result<SessionStats, DatabaseError> {
        aggregate_stats(
            self,
            user_id,
            permitted_dataset_ids,
            since,
            abandon_after_seconds,
        )
        .await
    }

    async fn cost_by_model(
        &self,
        user_id: Uuid,
        permitted_dataset_ids: &[Uuid],
        since: Option<DateTime<Utc>>,
    ) -> Result<Vec<CostByModelRow>, DatabaseError> {
        cost_by_model(self, user_id, permitted_dataset_ids, since).await
    }
}

#[cfg(test)]
mod abandon_threshold_tests {
    use super::*;

    /// A huge `session.abandon_after_seconds` must saturate, not panic every
    /// session get/list/stats call.
    #[test]
    fn huge_abandon_after_saturates_at_the_epoch() {
        for seconds in [
            u64::MAX,
            i64::MAX as u64,
            10_000_000_000_000,
            99_999_999_999_999,
        ] {
            assert_eq!(
                abandon_threshold_ts(seconds),
                DateTime::<Utc>::UNIX_EPOCH,
                "{seconds}"
            );
        }
    }

    #[test]
    fn ordinary_abandon_after_is_measured_back_from_now() {
        let before = Utc::now();
        let ts = abandon_threshold_ts(DEFAULT_ABANDON_AFTER_SECONDS);
        let after = Utc::now();
        let window = Duration::seconds(DEFAULT_ABANDON_AFTER_SECONDS as i64);
        assert!(ts >= before - window && ts <= after - window);
        assert!(abandon_threshold_ts(0) >= before);
    }
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code — panics are acceptable failures"
)]
mod session_cache_owner_tests {
    use super::*;

    fn row(user: &str, dataset: Option<&str>) -> session_record::Model {
        let now = Utc::now();
        session_record::Model {
            session_id: "s".to_string(),
            user_id: user.to_string(),
            dataset_id: dataset.map(str::to_string),
            agent_id: None,
            status: "running".to_string(),
            started_at: now,
            last_activity_at: now,
            ended_at: None,
            tokens_in: 0,
            tokens_out: 0,
            cost_usd: 0.0,
            embedding_tokens: 0,
            embedding_cost_usd: 0.0,
            error_count: 0,
            last_model: None,
        }
    }

    fn picked<'a>(rows: &'a [session_record::Model], caller: &str) -> Option<&'a str> {
        pick_session_cache_owner(rows, caller).map(|r| r.user_id.as_str())
    }

    #[test]
    fn no_rows_pick_nothing() {
        assert_eq!(picked(&[], "me"), None);
    }

    #[test]
    fn rows_with_a_dataset_form_the_pool() {
        // A non-caller row without a dataset loses to the caller's row with one.
        let rows = [row("other", None), row("me", Some("d"))];
        assert_eq!(picked(&rows, "me"), Some("me"));
    }

    #[test]
    fn without_any_dataset_every_visible_row_is_the_pool() {
        let rows = [row("me", None), row("other", None)];
        assert_eq!(picked(&rows, "me"), Some("other"));
        assert_eq!(picked(&rows[..1], "me"), Some("me"));
    }

    #[test]
    fn the_first_non_caller_row_of_the_pool_wins() {
        let rows = [
            row("me", Some("d1")),
            row("a", Some("d2")),
            row("b", Some("d3")),
        ];
        assert_eq!(picked(&rows, "me"), Some("a"));
    }
}
