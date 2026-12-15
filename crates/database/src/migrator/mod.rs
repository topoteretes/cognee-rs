use std::sync::OnceLock;

use sea_orm_migration::prelude::*;

mod helpers;
mod m20260914_000001_baseline;
mod m20260915_000001_pipeline_run_claims;
mod m20260916_000001_provenance_edge_id_rekey_guard;
mod m20260916_000001_provenance_pipeline_run_id;
mod m20260917_000001_graph_slug_indexes;
mod m20260918_000001_align_node_index_names;
mod m20261015_000001_search_history_dataset_id;
mod m20261016_000001_search_history_python_columns;
mod m20261020_000001_pipeline_runs_user_id;
mod m20261023_000001_dataset_database;
mod m20261028_000001_dataset_scoped_data;
mod m20261029_000001_drop_run_info_data;
mod m20261030_000001_drop_pipeline_run_claims;
mod m20261031_000001_improve_stamps_to_run_info;
mod m20261101_000001_provenance_edge_evidence;
mod m20261118_000001_data_system_metadata;
mod m20261125_000001_edges_endpoint_index;
mod m20261201_000001_pipeline_runs_parent_operation_id;
mod m20261208_000001_session_records_agent_and_embedding;

pub struct Migrator;

/// Supplier of migrations that run after [`core_migrations`].
pub type ExtraMigrations = fn() -> Vec<Box<dyn MigrationTrait>>;

static EXTRA_MIGRATIONS: OnceLock<ExtraMigrations> = OnceLock::new();

/// Register migrations to run after the core set.
///
/// Needed because sea-orm rejects a database whose `seaql_migrations` table
/// records a migration the running migrator does not know about
/// ("Migration file of version '…' is missing, this migration has been applied
/// but its file is missing"). A downstream crate that adds tables must therefore
/// extend the migrator that [`crate::initialize`] runs, rather than applying its
/// own migrator afterwards — downstream auth tables are the motivating case.
///
/// Call before the first connection is initialized; a second call is ignored and
/// reports `Err`. OSS-only builds never call it and are unaffected.
pub fn set_extra_migrations(supplier: ExtraMigrations) -> Result<(), ExtraMigrations> {
    EXTRA_MIGRATIONS.set(supplier)
}

/// OSS core migrations, exposed so downstream crates (e.g. one that adds
/// auth tables) can compose this list with their own additional migrations and register the merged set.
///
/// The OSS [`Migrator`] simply delegates to this accessor so behaviour is
/// unchanged for OSS-only builds.
pub fn core_migrations() -> Vec<Box<dyn MigrationTrait>> {
    vec![
        Box::new(m20260914_000001_baseline::Migration),
        Box::new(m20260915_000001_pipeline_run_claims::Migration),
        // The rekey guard sorts — and runs — before the schema changes below,
        // so a database it refuses is left exactly as it was found rather than
        // half-migrated. It only reads `edges`, which the baseline created, and
        // nothing between the baseline and here writes a row to it, so the
        // emptiness question it asks is the same at this position as at any
        // later one. Its name also sorts first among the `m20260916` pair
        // (`provenance_edge_id_…` < `provenance_pipeline_run_id`), so list order
        // and name order still agree.
        Box::new(m20260916_000001_provenance_edge_id_rekey_guard::Migration),
        Box::new(m20260916_000001_provenance_pipeline_run_id::Migration),
        Box::new(m20260917_000001_graph_slug_indexes::Migration),
        Box::new(m20260918_000001_align_node_index_names::Migration),
        Box::new(m20261015_000001_search_history_dataset_id::Migration),
        Box::new(m20261016_000001_search_history_python_columns::Migration),
        Box::new(m20261020_000001_pipeline_runs_user_id::Migration),
        Box::new(m20261023_000001_dataset_database::Migration),
        Box::new(m20261028_000001_dataset_scoped_data::Migration),
        Box::new(m20261029_000001_drop_run_info_data::Migration),
        Box::new(m20261030_000001_drop_pipeline_run_claims::Migration),
        Box::new(m20261031_000001_improve_stamps_to_run_info::Migration),
        Box::new(m20261101_000001_provenance_edge_evidence::Migration),
        Box::new(m20261118_000001_data_system_metadata::Migration),
        Box::new(m20261125_000001_edges_endpoint_index::Migration),
        Box::new(m20261201_000001_pipeline_runs_parent_operation_id::Migration),
        Box::new(m20261208_000001_session_records_agent_and_embedding::Migration),
    ]
}

#[async_trait::async_trait]
impl MigratorTrait for Migrator {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        let mut migrations = core_migrations();
        if let Some(supplier) = EXTRA_MIGRATIONS.get() {
            migrations.extend(supplier());
        }
        migrations
    }
}

/// Apply every pending migration of `M` with the transaction scope SeaORM 1.x
/// used: on Postgres, the whole run (bookkeeping table included) is one
/// transaction, so a failing migration leaves the schema where it started.
/// SeaORM 2.0 commits each migration on its own instead; its per-migration
/// transactions become savepoints inside this one. SQLite runs without a
/// transaction, as before.
pub(crate) async fn up_all<M: MigratorTrait>(
    db: &sea_orm::DatabaseConnection,
) -> Result<(), DbErr> {
    use sea_orm::TransactionTrait;
    if db.get_database_backend() == sea_orm::DbBackend::Postgres {
        let txn = db.begin().await?;
        M::up(&txn, None).await?;
        txn.commit().await
    } else {
        M::up(db, None).await
    }
}
