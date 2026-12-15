#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code — panics are acceptable failures"
)]
//! LIB-03 schema tests for `session_records` and `session_model_usage`.
//!
//! Validates the migration creates both tables with all required columns,
//! the four named indexes on `session_records`, and the SeaORM entity
//! types round-trip via `find_by_id` on the composite primary keys.
//!
//! The repository trait + impl + read-time effective-status helper land
//! in LIB-05 (separate test file `test_session_lifecycle_repo.rs`).

use chrono::{TimeZone, Utc};
use cognee_database::entities::{session_model_usage, session_record};
use cognee_database::{DatabaseConnection, connect, initialize, migrator::Migrator};
use sea_orm::{
    ActiveModelTrait, ConnectionTrait, DatabaseBackend, EntityTrait, Set, Statement,
    TransactionTrait,
};
use sea_orm_migration::MigratorTrait;

async fn make_db() -> DatabaseConnection {
    let db = connect("sqlite::memory:").await.expect("connect");
    initialize(&db).await.expect("initialize");
    db
}

async fn column_names(db: &DatabaseConnection, table: &str) -> Vec<String> {
    let rows = db
        .query_all_raw(Statement::from_string(
            DatabaseBackend::Sqlite,
            format!("PRAGMA table_info({table})"),
        ))
        .await
        .unwrap_or_else(|e| panic!("PRAGMA table_info({table}) failed: {e}"));
    rows.iter()
        .map(|row| {
            row.try_get::<String>("", "name")
                .expect("PRAGMA table_info row missing 'name'")
        })
        .collect()
}

async fn index_names(db: &DatabaseConnection, table: &str) -> Vec<String> {
    let rows = db
        .query_all_raw(Statement::from_string(
            DatabaseBackend::Sqlite,
            format!(
                "SELECT name FROM sqlite_master WHERE type='index' AND tbl_name='{table}' AND name NOT LIKE 'sqlite_%'"
            ),
        ))
        .await
        .unwrap_or_else(|e| panic!("index query failed: {e}"));
    rows.iter()
        .map(|row| {
            row.try_get::<String>("", "name")
                .expect("sqlite_master index row missing 'name'")
        })
        .collect()
}

#[tokio::test]
async fn migration_creates_session_records_table() {
    let db = make_db().await;
    let cols = column_names(&db, "session_records").await;

    let expected = [
        "session_id",
        "user_id",
        "dataset_id",
        "agent_id",
        "status",
        "started_at",
        "last_activity_at",
        "ended_at",
        "tokens_in",
        "tokens_out",
        "cost_usd",
        "embedding_tokens",
        "embedding_cost_usd",
        "error_count",
        "last_model",
    ];
    for col in expected {
        assert!(
            cols.iter().any(|c| c == col),
            "session_records missing column '{col}' — got {cols:?}"
        );
    }
    assert_eq!(
        cols.len(),
        expected.len(),
        "session_records has unexpected extra columns: {cols:?}"
    );
}

#[tokio::test]
async fn migration_creates_session_model_usage_table() {
    let db = make_db().await;
    let cols = column_names(&db, "session_model_usage").await;

    let expected = [
        "session_id",
        "user_id",
        "model",
        "tokens_in",
        "tokens_out",
        "cost_usd",
        "updated_at",
    ];
    for col in expected {
        assert!(
            cols.iter().any(|c| c == col),
            "session_model_usage missing column '{col}' — got {cols:?}"
        );
    }
    assert_eq!(
        cols.len(),
        expected.len(),
        "session_model_usage has unexpected extra columns: {cols:?}"
    );
}

#[tokio::test]
async fn migration_creates_expected_indexes() {
    let db = make_db().await;
    let indexes = index_names(&db, "session_records").await;

    for ix in [
        "ix_session_records_user_id",
        "ix_session_records_dataset_id",
        "ix_session_records_last_activity_at",
        "ix_session_records_status",
        "ix_session_records_agent_id",
    ] {
        assert!(
            indexes.iter().any(|i| i == ix),
            "missing index '{ix}' — got {indexes:?}"
        );
    }
}

#[tokio::test]
async fn migration_is_idempotent_under_repeat() {
    let db = make_db().await;

    // The Migrator records each migration in `seaql_migrations`. Re-running
    // the migration manually inside a transaction (so we can roll back if
    // the impl is non-idempotent without breaking later tests) must
    // succeed because every step uses `if_not_exists()`.
    let txn = db.begin().await.expect("begin txn");
    Migrator::up(&txn, None)
        .await
        .expect("re-running migrations is idempotent");
    txn.commit().await.expect("commit txn");

    // Tables remain queryable after the second run.
    let cols = column_names(&db, "session_records").await;
    assert!(cols.iter().any(|c| c == "session_id"));
    let cols = column_names(&db, "session_model_usage").await;
    assert!(cols.iter().any(|c| c == "model"));
}

#[tokio::test]
async fn roundtrip_session_record_entity() {
    let db = make_db().await;

    let session_id = "cc_test_abcdef123456".to_string();
    let user_id = "00000000000000000000000000000001".to_string();
    let dataset_id = "00000000000000000000000000000002".to_string();
    let started_at = Utc
        .with_ymd_and_hms(2026, 4, 29, 12, 0, 0)
        .single()
        .expect("valid timestamp");
    let last_activity_at = Utc
        .with_ymd_and_hms(2026, 4, 29, 12, 5, 0)
        .single()
        .expect("valid timestamp");

    let am = session_record::ActiveModel {
        session_id: Set(session_id.clone()),
        user_id: Set(user_id.clone()),
        dataset_id: Set(Some(dataset_id.clone())),
        agent_id: Set(Some("my-agent-ab12cd34ef56".to_string())),
        status: Set("running".to_string()),
        started_at: Set(started_at),
        last_activity_at: Set(last_activity_at),
        ended_at: Set(None),
        tokens_in: Set(123),
        tokens_out: Set(456),
        cost_usd: Set(0.0042_f64),
        embedding_tokens: Set(789),
        embedding_cost_usd: Set(0.0001_f64),
        error_count: Set(0),
        last_model: Set(Some("gpt-4o-mini".to_string())),
    };
    am.insert(&db).await.expect("insert session_record");

    let row = session_record::Entity::find_by_id((session_id.clone(), user_id.clone()))
        .one(&db)
        .await
        .expect("find_by_id")
        .expect("row present");

    assert_eq!(row.session_id, session_id);
    assert_eq!(row.user_id, user_id);
    assert_eq!(row.dataset_id.as_deref(), Some(dataset_id.as_str()));
    assert_eq!(row.agent_id.as_deref(), Some("my-agent-ab12cd34ef56"));
    assert_eq!(row.status, "running");
    assert_eq!(row.started_at, started_at);
    assert_eq!(row.last_activity_at, last_activity_at);
    assert!(row.ended_at.is_none());
    assert_eq!(row.tokens_in, 123);
    assert_eq!(row.tokens_out, 456);
    assert!((row.cost_usd - 0.0042).abs() < 1e-9);
    assert_eq!(row.embedding_tokens, 789);
    assert!((row.embedding_cost_usd - 0.0001).abs() < 1e-12);
    assert_eq!(row.error_count, 0);
    assert_eq!(row.last_model.as_deref(), Some("gpt-4o-mini"));

    // to_dict() preserves the Python field ordering
    // (`SessionRecord.to_dict()`, `models.py`): `agent_id` after
    // `dataset_id`, the embedding counters after `cost_usd`.
    let dict = row.to_dict();
    let keys: Vec<&str> = dict
        .as_object()
        .expect("to_dict returns an object")
        .keys()
        .map(|s| s.as_str())
        .collect();
    assert_eq!(
        keys,
        vec![
            "session_id",
            "user_id",
            "dataset_id",
            "agent_id",
            "status",
            "started_at",
            "last_activity_at",
            "ended_at",
            "tokens_in",
            "tokens_out",
            "cost_usd",
            "embedding_tokens",
            "embedding_cost_usd",
            "error_count",
            "last_model",
        ]
    );
}

#[tokio::test]
async fn roundtrip_session_model_usage_entity() {
    let db = make_db().await;

    let session_id = "cc_test_zzzzzzzzzzzz".to_string();
    let user_id = "00000000000000000000000000000003".to_string();
    let model = "gpt-4o".to_string();
    let updated_at = Utc
        .with_ymd_and_hms(2026, 4, 29, 13, 0, 0)
        .single()
        .expect("valid timestamp");

    let am = session_model_usage::ActiveModel {
        session_id: Set(session_id.clone()),
        user_id: Set(user_id.clone()),
        model: Set(model.clone()),
        tokens_in: Set(11),
        tokens_out: Set(22),
        cost_usd: Set(0.01_f64),
        updated_at: Set(updated_at),
    };
    am.insert(&db).await.expect("insert session_model_usage");

    let row = session_model_usage::Entity::find_by_id((
        session_id.clone(),
        user_id.clone(),
        model.clone(),
    ))
    .one(&db)
    .await
    .expect("find_by_id")
    .expect("row present");

    assert_eq!(row.session_id, session_id);
    assert_eq!(row.user_id, user_id);
    assert_eq!(row.model, model);
    assert_eq!(row.tokens_in, 11);
    assert_eq!(row.tokens_out, 22);
    assert!((row.cost_usd - 0.01).abs() < 1e-9);
    assert_eq!(row.updated_at, updated_at);

    let dict = row.to_dict();
    let keys: Vec<&str> = dict
        .as_object()
        .expect("to_dict returns an object")
        .keys()
        .map(|s| s.as_str())
        .collect();
    assert_eq!(
        keys,
        vec![
            "session_id",
            "user_id",
            "model",
            "tokens_in",
            "tokens_out",
            "cost_usd",
            "updated_at",
        ]
    );
}

// ---------------------------------------------------------------------------
// m20261208_000001_session_records_agent_and_embedding (SDK-1884)
// ---------------------------------------------------------------------------

/// The migration this section covers; every migration before it is the
/// state a database has when it runs.
const AGENT_AND_EMBEDDING_MIGRATION: &str = "m20261208_000001_session_records_agent_and_embedding";

/// How many migrations run before [`AGENT_AND_EMBEDDING_MIGRATION`].
fn migrations_before_agent_and_embedding() -> u32 {
    let names: Vec<String> = Migrator::migrations()
        .iter()
        .map(|m| m.name().to_string())
        .collect();
    let position = names
        .iter()
        .position(|n| n == AGENT_AND_EMBEDDING_MIGRATION)
        .unwrap_or_else(|| panic!("{AGENT_AND_EMBEDDING_MIGRATION} not in chain: {names:?}"));
    u32::try_from(position).expect("chain fits in u32")
}

/// A file-backed database (fresh connections must see the same schema).
async fn file_db(tmp: &tempfile::TempDir) -> DatabaseConnection {
    let url = format!(
        "sqlite://{}?mode=rwc",
        tmp.path().join("sessions.db").display()
    );
    connect(&url).await.expect("connect")
}

async fn exec(db: &DatabaseConnection, sql: &str) {
    db.execute_raw(Statement::from_string(
        DatabaseBackend::Sqlite,
        sql.to_string(),
    ))
    .await
    .unwrap_or_else(|e| panic!("statement failed ({sql}): {e}"));
}

/// `(notnull, dflt_value)` of `table.column` from `PRAGMA table_info`.
async fn column_spec(db: &DatabaseConnection, table: &str, column: &str) -> (bool, Option<String>) {
    let row = db
        .query_one_raw(Statement::from_string(
            DatabaseBackend::Sqlite,
            format!(
                "SELECT \"notnull\" AS nn, dflt_value FROM pragma_table_info('{table}') \
                 WHERE name = '{column}'"
            ),
        ))
        .await
        .expect("pragma query")
        .unwrap_or_else(|| panic!("{table}.{column} missing"));
    let nn: i64 = row.try_get("", "nn").expect("notnull");
    let default: Option<String> = row.try_get("", "dflt_value").expect("dflt_value");
    (nn != 0, default)
}

async fn count_columns_named(db: &DatabaseConnection, column: &str) -> usize {
    db.query_all_raw(Statement::from_string(
        DatabaseBackend::Sqlite,
        format!("SELECT name FROM pragma_table_info('session_records') WHERE name = '{column}'"),
    ))
    .await
    .expect("column probe")
    .len()
}

/// On a fresh database the columns carry Python's nullability and server
/// defaults, so a row an older writer inserts without them reads 0.
#[tokio::test]
async fn agent_and_embedding_columns_on_a_fresh_database() {
    let db = make_db().await;

    assert!(
        !column_spec(&db, "session_records", "agent_id").await.0,
        "agent_id must be nullable"
    );
    let (nn, default) = column_spec(&db, "session_records", "embedding_tokens").await;
    assert!(nn, "embedding_tokens must be NOT NULL");
    assert_eq!(default.as_deref(), Some("0"));
    let (nn, default) = column_spec(&db, "session_records", "embedding_cost_usd").await;
    assert!(nn, "embedding_cost_usd must be NOT NULL");
    assert!(
        default
            .as_deref()
            .is_some_and(|d| d.parse::<f64>() == Ok(0.0)),
        "embedding_cost_usd default must be 0, got {default:?}"
    );

    // A writer that predates the columns (the pre-SDK-1884 insert).
    exec(
        &db,
        "INSERT INTO session_records (session_id, user_id, status, started_at, \
         last_activity_at, tokens_in, tokens_out, cost_usd, error_count) VALUES \
         ('old', '00000000000000000000000000000001', 'running', \
          '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', 0, 0, 0.0, 0)",
    )
    .await;
    let row = session_record::Entity::find_by_id((
        "old".to_string(),
        "00000000000000000000000000000001".to_string(),
    ))
    .one(&db)
    .await
    .expect("find")
    .expect("row");
    assert_eq!(row.agent_id, None);
    assert_eq!(row.embedding_tokens, 0);
    assert_eq!(row.embedding_cost_usd, 0.0);
}

/// Python's alembic `a7c2e9f4b8d1` / `d4a8e2f6b1c9` may run on the shared
/// database first: the Rust migration then finds the columns and the index
/// already there and must skip them, not fail with "duplicate column name".
#[tokio::test]
async fn agent_and_embedding_migration_tolerates_python_alembic_first() {
    let tmp = tempfile::TempDir::new().expect("temp dir");
    let db = file_db(&tmp).await;
    Migrator::up(&db, Some(migrations_before_agent_and_embedding()))
        .await
        .expect("chain up to the new migration");
    assert_eq!(count_columns_named(&db, "agent_id").await, 0);

    // What the two alembic revisions emit on SQLite.
    exec(
        &db,
        "ALTER TABLE session_records ADD COLUMN agent_id VARCHAR",
    )
    .await;
    exec(
        &db,
        "CREATE INDEX ix_session_records_agent_id ON session_records (agent_id)",
    )
    .await;
    exec(
        &db,
        "ALTER TABLE session_records ADD COLUMN embedding_tokens INTEGER DEFAULT '0' NOT NULL",
    )
    .await;
    exec(
        &db,
        "ALTER TABLE session_records ADD COLUMN embedding_cost_usd FLOAT DEFAULT '0' NOT NULL",
    )
    .await;

    initialize(&db)
        .await
        .expect("initialize must skip what Python already added");

    for column in ["agent_id", "embedding_tokens", "embedding_cost_usd"] {
        assert_eq!(count_columns_named(&db, column).await, 1, "{column}");
    }
    let agent_indexes = index_names(&db, "session_records")
        .await
        .into_iter()
        .filter(|i| i == "ix_session_records_agent_id")
        .count();
    assert_eq!(agent_indexes, 1);
}

/// A database whose `session_records` Python's `create_all` made: every new
/// column present, the counters NOT NULL with **no** server default (the
/// SQLAlchemy defaults are client-side). The baseline's `if_not_exists` keeps
/// the table, the new migration accepts its columns, and the Rust writers
/// still work because they list every counter.
#[tokio::test]
async fn agent_and_embedding_migration_accepts_a_python_created_table() {
    use cognee_database::{SessionLifecycleDb, UsageKind};

    let tmp = tempfile::TempDir::new().expect("temp dir");
    let db = file_db(&tmp).await;
    exec(
        &db,
        "CREATE TABLE session_records (\
           session_id VARCHAR NOT NULL, user_id CHAR(32) NOT NULL, dataset_id CHAR(32), \
           agent_id VARCHAR, status VARCHAR NOT NULL, started_at DATETIME NOT NULL, \
           last_activity_at DATETIME NOT NULL, ended_at DATETIME, \
           tokens_in INTEGER NOT NULL, tokens_out INTEGER NOT NULL, cost_usd FLOAT NOT NULL, \
           embedding_tokens INTEGER NOT NULL, embedding_cost_usd FLOAT NOT NULL, \
           error_count INTEGER NOT NULL, last_model TEXT, \
           PRIMARY KEY (session_id, user_id))",
    )
    .await;
    exec(
        &db,
        "CREATE INDEX ix_session_records_agent_id ON session_records (agent_id)",
    )
    .await;

    initialize(&db)
        .await
        .expect("a Python-created session_records must migrate");

    let user = uuid::Uuid::new_v4();
    db.ensure_and_touch_session("s", user, None, Some("agent-1"))
        .await
        .expect("insert without server defaults");
    db.accumulate_usage(
        "s",
        user,
        Some("text-embedding-3-small"),
        0,
        0,
        0.0,
        12,
        0.5,
        UsageKind::Embedding,
        false,
    )
    .await
    .expect("embedding usage");
    let row = db
        .get_session_row(
            "s",
            user,
            &[],
            false,
            cognee_database::DEFAULT_ABANDON_AFTER_SECONDS,
        )
        .await
        .expect("get")
        .expect("row");
    assert_eq!(row.record.agent_id.as_deref(), Some("agent-1"));
    assert_eq!(row.record.embedding_tokens, 12);
    assert_eq!(row.record.tokens_in, 0);
}

/// `down` removes the index and the three columns, and running `up` again
/// restores them: the migration is reversible.
#[tokio::test]
async fn agent_and_embedding_migration_round_trips_down_and_up() {
    let tmp = tempfile::TempDir::new().expect("temp dir");
    let db = file_db(&tmp).await;
    initialize(&db).await.expect("initialize");

    let after = u32::try_from(Migrator::migrations().len()).expect("fits")
        - migrations_before_agent_and_embedding();
    Migrator::down(&db, Some(after)).await.expect("down");
    for column in ["agent_id", "embedding_tokens", "embedding_cost_usd"] {
        assert_eq!(count_columns_named(&db, column).await, 0, "{column}");
    }
    assert!(
        !index_names(&db, "session_records")
            .await
            .iter()
            .any(|i| i == "ix_session_records_agent_id")
    );

    Migrator::up(&db, None).await.expect("up again");
    for column in ["agent_id", "embedding_tokens", "embedding_cost_usd"] {
        assert_eq!(count_columns_named(&db, column).await, 1, "{column}");
    }
}

/// The Postgres side of [`agent_and_embedding_migration_tolerates_python_alembic_first`]:
/// Python's alembic DDL there (`VARCHAR`, `INTEGER`, `FLOAT`, which Postgres
/// stores as `double precision`) must pass the helper's type check, and the
/// Rust writers must work on the result. Runs when `TEST_POSTGRES_URL` is set.
#[tokio::test]
async fn agent_and_embedding_migration_tolerates_python_alembic_first_pg() {
    use cognee_database::{SessionLifecycleDb, UsageKind};

    let Some(base) = cognee_test_utils::test_postgres_url() else {
        return;
    };
    let temp = cognee_test_utils::create_temp_postgres_db(&base)
        .await
        .expect("create temp postgres db");
    let db = connect(temp.url()).await.expect("connect");
    Migrator::up(&db, Some(migrations_before_agent_and_embedding()))
        .await
        .expect("chain up to the new migration");
    for sql in [
        "ALTER TABLE session_records ADD COLUMN agent_id VARCHAR",
        "CREATE INDEX ix_session_records_agent_id ON session_records (agent_id)",
        "ALTER TABLE session_records ADD COLUMN embedding_tokens INTEGER DEFAULT '0' NOT NULL",
        "ALTER TABLE session_records ADD COLUMN embedding_cost_usd FLOAT DEFAULT '0' NOT NULL",
    ] {
        db.execute_unprepared(sql)
            .await
            .unwrap_or_else(|e| panic!("simulated alembic statement failed ({sql}): {e}"));
    }

    initialize(&db)
        .await
        .expect("initialize must accept the columns Python added");

    let user = uuid::Uuid::new_v4();
    db.ensure_and_touch_session("s", user, None, Some("agent-1"))
        .await
        .expect("ensure");
    db.accumulate_usage(
        "s",
        user,
        Some("text-embedding-3-small"),
        0,
        0,
        0.0,
        5,
        0.1,
        UsageKind::Embedding,
        false,
    )
    .await
    .expect("embedding usage");
    let row = db
        .get_session_row(
            "s",
            user,
            &[],
            false,
            cognee_database::DEFAULT_ABANDON_AFTER_SECONDS,
        )
        .await
        .expect("get")
        .expect("row");
    assert_eq!(row.record.agent_id.as_deref(), Some("agent-1"));
    assert_eq!(row.record.embedding_tokens, 5);

    drop(db);
    temp.cleanup().await;
}
