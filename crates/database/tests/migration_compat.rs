#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code — panics are acceptable failures"
)]
//! Migration compatibility tests.
//!
//! Verifies that `initialize()` (which runs SeaORM migrations) behaves
//! correctly in idempotent, fresh, and data-preserving scenarios.
//!
//! Each test is instantiated twice: once with SQLite and once with PostgreSQL.
//! The PostgreSQL variant is skipped automatically when the `DB_PROVIDER`
//! environment variable is not set to `"postgres"`.

use cognee_database::migrator::Migrator;

use cognee_database::{connect, initialize};
use sea_orm::ConnectionTrait;

/// Return all user-visible table names using a backend-aware query.
async fn table_names(db: &cognee_database::DatabaseConnection) -> Vec<String> {
    use sea_orm::DatabaseBackend;
    let (sql, col): (&str, &str) = match db.get_database_backend() {
        DatabaseBackend::Sqlite => (
            "SELECT name FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%'",
            "name",
        ),
        DatabaseBackend::Postgres => (
            "SELECT table_name FROM information_schema.tables \
             WHERE table_schema = 'public' AND table_type = 'BASE TABLE'",
            "table_name",
        ),
        _ => panic!("unsupported database backend"),
    };
    let rows = db
        .query_all_raw(sea_orm::Statement::from_string(
            db.get_database_backend(),
            sql.to_string(),
        ))
        .await
        .expect("table_names query failed");

    rows.iter()
        .map(|row| row.try_get::<String>("", col).unwrap())
        .collect()
}

// ---------------------------------------------------------------------------
// D1.1 — initialize() twice must not error; data table must still exist
// ---------------------------------------------------------------------------

async fn impl_migration_is_idempotent(url: &str) {
    let db = connect(url).await.expect("connect");
    initialize(&db).await.expect("first initialize");
    initialize(&db)
        .await
        .expect("second initialize (idempotent)");

    let tables = table_names(&db).await;
    assert!(
        tables.iter().any(|t| t == "data"),
        "data table missing after double initialize — tables: {tables:?}"
    );
}

#[tokio::test]
async fn migration_is_idempotent_sqlite() {
    let tmp = tempfile::TempDir::new().expect("create temp dir");
    let db_path = tmp.path().join("idempotent.db");
    let url = format!("sqlite://{}?mode=rwc", db_path.display());
    impl_migration_is_idempotent(&url).await;
}

#[tokio::test]
#[serial_test::serial]
async fn migration_is_idempotent_pg() {
    let Some(url) = cognee_test_utils::pg_test_url() else {
        return;
    };
    impl_migration_is_idempotent(&url).await;
}

// ---------------------------------------------------------------------------
// D1.2 — After initialize(), every expected table must be present
// ---------------------------------------------------------------------------

async fn impl_migration_creates_all_tables(url: &str) {
    let db = connect(url).await.expect("connect");
    initialize(&db).await.expect("initialize");

    let tables = table_names(&db).await;

    let expected_tables = [
        "datasets",
        "data",
        "queries",
        "results",
        "nodes",
        "edges",
        "pipeline_runs",
        "task_runs",
        "graph_metrics",
    ];

    for table in expected_tables {
        assert!(
            tables.iter().any(|t| t == table),
            "expected table '{table}' missing after initialize — tables: {tables:?}"
        );
    }
}

#[tokio::test]
async fn migration_from_empty_db_sqlite() {
    let tmp = tempfile::TempDir::new().expect("create temp dir");
    let db_path = tmp.path().join("fresh.db");
    let url = format!("sqlite://{}?mode=rwc", db_path.display());
    impl_migration_creates_all_tables(&url).await;
}

#[tokio::test]
#[serial_test::serial]
async fn migration_from_empty_db_pg() {
    let Some(url) = cognee_test_utils::pg_test_url() else {
        return;
    };
    impl_migration_creates_all_tables(&url).await;
}

// ---------------------------------------------------------------------------
// D1.3 — Data inserted before re-initialize() must survive
// ---------------------------------------------------------------------------

async fn impl_migration_preserves_existing_data(url: &str) {
    let db = connect(url).await.expect("connect");
    initialize(&db).await.expect("first initialize");

    // Insert a row into `datasets` using raw SQL with a unique UUID.
    let dataset_id = uuid::Uuid::new_v4().to_string();
    let owner_id = uuid::Uuid::new_v4().to_string();
    let now = chrono::Utc::now().to_rfc3339();
    db.execute_raw(sea_orm::Statement::from_string(
        db.get_database_backend(),
        format!(
            "INSERT INTO datasets (id, name, owner_id, created_at) \
             VALUES ('{dataset_id}', 'test-dataset', '{owner_id}', '{now}')"
        ),
    ))
    .await
    .expect("insert dataset row");

    // Re-initialize — must not destroy the row.
    initialize(&db).await.expect("second initialize");

    // Verify the row is still present.
    let rows = db
        .query_all_raw(sea_orm::Statement::from_string(
            db.get_database_backend(),
            format!("SELECT id, name FROM datasets WHERE id = '{dataset_id}'"),
        ))
        .await
        .expect("select dataset row");

    assert_eq!(
        rows.len(),
        1,
        "expected 1 row for dataset {dataset_id}, got {}",
        rows.len()
    );

    let name: String = rows[0].try_get("", "name").unwrap();
    assert_eq!(name, "test-dataset", "dataset name mismatch after re-init");
}

#[tokio::test]
async fn migration_preserves_existing_data_sqlite() {
    let tmp = tempfile::TempDir::new().expect("create temp dir");
    let db_path = tmp.path().join("preserve.db");
    let url = format!("sqlite://{}?mode=rwc", db_path.display());
    impl_migration_preserves_existing_data(&url).await;
}

#[tokio::test]
#[serial_test::serial]
async fn migration_preserves_existing_data_pg() {
    let Some(url) = cognee_test_utils::pg_test_url() else {
        return;
    };
    impl_migration_preserves_existing_data(&url).await;
}

// ---------------------------------------------------------------------------
// D1.4 — Baseline creates all 30 relational tables + seeds 4 permissions
// ---------------------------------------------------------------------------

#[tokio::test]
async fn baseline_creates_full_table_set_sqlite() {
    // Auth tables (principals, permissions, acls, tenants, users, roles,
    // user_tenants, user_roles, user_api_key, role/user/tenant_default_permissions,
    // principal_configuration) are not part of the OSS schema. The OSS
    // chain leaves the 16 non-auth tables listed here (the baseline also creates
    // `dataset_data`, which `m20261028_000001_dataset_scoped_data` drops).
    let db = connect("sqlite::memory:").await.expect("connect");
    initialize(&db).await.expect("initialize");
    let tables = table_names(&db).await;
    for t in [
        "datasets",
        "data",
        "queries",
        "results",
        "nodes",
        "edges",
        "pipeline_runs",
        "task_runs",
        "graph_metrics",
        "sync_operations",
        "notebooks",
        "pipeline_run_payload_fields",
        "session_records",
        "session_model_usage",
        "dataset_configurations",
        "provenance_edge_evidence",
    ] {
        assert!(
            tables.iter().any(|x| x == t),
            "missing table {t}: {tables:?}"
        );
    }
    // `graph_sync_checkpoints` is retired: the improve watermarks live in the
    // operation rows' `run_info`.
    assert!(
        !tables.iter().any(|x| x == "graph_sync_checkpoints"),
        "graph_sync_checkpoints must be dropped by the stamps migration: {tables:?}"
    );
    // `dataset_data` is retired: membership is `data.dataset_id`.
    assert!(
        !tables.iter().any(|x| x == "dataset_data"),
        "dataset_data must be dropped by the dataset-scoping migration: {tables:?}"
    );
    // The OSS migrator must NOT create any of the moved auth tables.
    for t in [
        "principals",
        "permissions",
        "acls",
        "tenants",
        "users",
        "roles",
        "user_tenants",
        "user_roles",
        "user_api_key",
        "role_default_permissions",
        "user_default_permissions",
        "tenant_default_permissions",
        "principal_configuration",
    ] {
        assert!(
            !tables.iter().any(|x| x == t),
            "OSS migrator unexpectedly created moved auth table {t}: {tables:?}"
        );
    }
}

// ---------------------------------------------------------------------------
// D1.5 — Migration-chain shape
// ---------------------------------------------------------------------------

/// The chain is one squashed baseline followed by additive migrations, and this
/// pins the count so re-splitting the baseline — or adding a migration without
/// meaning to — fails loudly.
///
/// D1.5 originally required *exactly* one migration, because the baseline
/// squashed 14 predecessors for 0.1.0 when "there is no deployed schema to
/// upgrade from" (see the baseline's module docs). That premise expired once
/// 0.2.0 databases existed: editing the baseline to add a table leaves every
/// already-migrated database without it, and the first query against that
/// table then fails at runtime. Additive migrations after the baseline are the
/// only way to change the schema without breaking existing deployments.
///
/// Bump this deliberately, with the same reasoning, when a migration is added.
/// Bumped to 3 for `m20260916_000001_provenance_pipeline_run_id`: `nodes` and
/// `edges` gain the nullable run-ownership column, which existing 0.2.0
/// databases must acquire without their baseline being rewritten.
/// Bumped to 4 for `m20260917_000001_graph_slug_indexes`: the rollback sweep's
/// exclusivity check correlates on `slug` alone, which neither table could
/// serve, so both gain a standalone `slug` index — again something existing
/// databases must acquire without the baseline being rewritten.
/// Bumped to 5 for `m20260918_000001_align_node_index_names`: the two `nodes`
/// composites are recreated under Python's names, so a shared database stops
/// carrying two byte-identical indexes over the same columns.
/// Bumped to 6 for `m20260916_000001_provenance_edge_id_rekey_guard`: it is
/// additive in the sense that matters here — it only reads, and it leaves an
/// already-migrated database exactly as it found it — but it is still a real
/// chain entry, so it is pinned like the rest. It sits third, ahead of the
/// three schema changes above, so a database it refuses is left untouched.
/// Bumped to 7 for `m20261015_000001_search_history_dataset_id`: `queries` and
/// `results` gain nullable `dataset_id` and `updated_at`, which existing
/// databases must acquire without the baseline being rewritten.
/// Bumped to 8 for `m20261016_000001_search_history_python_columns`: the
/// history columns are renamed to Python's names in place, so existing
/// databases keep their rows.
/// Bumped to 9 for `m20261020_000001_pipeline_runs_user_id`: `pipeline_runs`
/// gains the nullable triggering-user column and its index (Python alembic
/// `a7f3c9e1b5d2`), again without rewriting the baseline.
/// Bumped to 10 for `m20261023_000001_dataset_database`: the per-dataset
/// storage table (Python's `dataset_database`, SDK-1162), created only if
/// missing because a database Python migrated already has it.
/// Bumped to 11 for `m20261028_000001_dataset_scoped_data`: `data` rows become
/// dataset-scoped (`data.dataset_id`, `data.legacy_id`) and `dataset_data` is
/// backfilled into them and dropped (Python alembic `d6e8f0a2b4c6`).
/// Bumped to 12 for `m20261029_000001_drop_run_info_data`: the `data` key is
/// stripped from stored `pipeline_runs.run_info` (Python alembic
/// `b7e4c2a9d6f1`, COG-6089).
/// Bumped to 13 for `m20261030_000001_drop_pipeline_run_claims`: the Rust-only
/// exclusive-run claim table goes with the claim (SDK-1039).
/// Bumped to 14 for `m20261031_000001_improve_stamps_to_run_info`: the improve
/// stage watermarks move into the `improve` operation rows' `run_info`, as in
/// Python, and `graph_sync_checkpoints` is dropped (SDK-1039).
/// Bumped to 15 for `m20261101_000001_provenance_edge_evidence`: the
/// graph-edge evidence sidecar (Python alembic `f3a7b9c1d2e4`, SDK-1037),
/// created only if missing because a database Python migrated already has it.
/// Bumped to 16 for `m20261118_000001_data_system_metadata`: the nullable
/// `data.system_metadata` route stamp (Python alembic `f2b4c6d8e0a1`,
/// SDK-1053), added only if missing.
/// Bumped to 17 for `m20261125_000001_edges_endpoint_index`: an index on the
/// `edges` ledger's endpoint columns, which the per-document delete's triple
/// exclusivity correlates on (SDK-1694 O6), created only if missing.
/// Bumped to 18 for `m20261201_000001_pipeline_runs_parent_operation_id`: the
/// nullable `pipeline_runs.parent_operation_id` and its index (Python alembic
/// `a7f3c9e1b5d2`, SDK-1694 F6), added only if missing.
/// Bumped to 19 for `m20261208_000001_session_records_agent_and_embedding`:
/// `session_records.agent_id` (+ index) and the embedding usage counters
/// (Python alembic `a7c2e9f4b8d1` / `d4a8e2f6b1c9`, SDK-1884), added only if
/// missing.
#[test]
fn relational_chain_is_baseline_plus_additive_migrations() {
    use sea_orm_migration::MigratorTrait;
    let names: Vec<String> = Migrator::migrations()
        .iter()
        .map(|m| m.name().to_string())
        .collect();
    assert_eq!(
        names.len(),
        19,
        "unexpected migration-chain length — chain: {names:?}"
    );
    assert!(
        names[0].contains("baseline"),
        "the squashed baseline must stay first in the chain — chain: {names:?}"
    );
}

// ---------------------------------------------------------------------------
// Cross-SDK: Python may add `pipeline_run_id` first
// ---------------------------------------------------------------------------

/// Rust and Python migrate the same SQLite file and either SDK can go first.
/// Python's alembic revision `aa753a730673` adds `nodes.pipeline_run_id` /
/// `edges.pipeline_run_id` and their indexes under exactly the names Rust's
/// migration uses, so when Python wins the race Rust must skip what is already
/// there instead of failing with "duplicate column name".
///
/// `migration_is_idempotent_sqlite` does not cover this: it re-runs a
/// *recorded* migration, which sea-orm skips before the guard is reached.
#[tokio::test]
async fn migration_tolerates_pipeline_run_id_added_by_python_first() {
    use sea_orm_migration::MigratorTrait;

    let tmp = tempfile::TempDir::new().expect("create temp dir");
    let db_path = tmp.path().join("python_first.db");
    let url = format!("sqlite://{}?mode=rwc", db_path.display());
    let db = connect(&url).await.expect("connect");

    // Everything up to, but excluding, the run-ownership migration.
    Migrator::up(&db, Some(2))
        .await
        .expect("baseline + pipeline_run_claims");

    // Stand in for alembic `aa753a730673` having run first.
    for sql in [
        "ALTER TABLE nodes ADD COLUMN pipeline_run_id CHAR(32)",
        "CREATE INDEX ix_nodes_pipeline_run_id ON nodes (pipeline_run_id)",
        "ALTER TABLE edges ADD COLUMN pipeline_run_id CHAR(32)",
        "CREATE INDEX ix_edges_pipeline_run_id ON edges (pipeline_run_id)",
    ] {
        db.execute_raw(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Sqlite,
            sql.to_string(),
        ))
        .await
        .unwrap_or_else(|e| panic!("simulated alembic statement failed ({sql}): {e}"));
    }

    initialize(&db)
        .await
        .expect("initialize must skip what Python already created");

    // Exactly one column and one index per table — nothing duplicated.
    for (table, index) in [
        ("nodes", "ix_nodes_pipeline_run_id"),
        ("edges", "ix_edges_pipeline_run_id"),
    ] {
        let columns = db
            .query_all_raw(sea_orm::Statement::from_string(
                sea_orm::DatabaseBackend::Sqlite,
                format!(
                    "SELECT name FROM pragma_table_info('{table}') WHERE name = 'pipeline_run_id'"
                ),
            ))
            .await
            .expect("column probe");
        assert_eq!(
            columns.len(),
            1,
            "{table}.pipeline_run_id must exist exactly once"
        );

        let indexes = db
            .query_all_raw(sea_orm::Statement::from_string(
                sea_orm::DatabaseBackend::Sqlite,
                format!(
                    "SELECT name FROM sqlite_master \
                     WHERE type = 'index' AND tbl_name = '{table}' AND name = '{index}'"
                ),
            ))
            .await
            .expect("index probe");
        assert_eq!(indexes.len(), 1, "index {index} must exist exactly once");
    }
}
