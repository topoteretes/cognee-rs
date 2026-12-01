//! Adds `pipeline_runs.parent_operation_id` — the `pipeline_run_id` of the
//! operation a run ran under — plus its index (SDK-1694 F6).
//!
//! Python added the same column in alembic revision `a7f3c9e1b5d2`
//! (`cognee/alembic/versions/a7f3c9e1b5d2_extend_pipeline_runs_operation_record.py:47, 58@e27c7903`):
//! nullable, no backfill, index `ix_pipeline_runs_parent_operation_id`, both
//! added only when missing. Python writes it on a run's terminal row
//! (`log_pipeline_run_complete.py:45`, `log_pipeline_run_error.py:76`), never
//! on its `STARTED` row; the improve change check leaves out the runs whose
//! terminal row names the stamped improve operation
//! (`cognee/modules/improve/watermarks.py:128-137`). Rust writes it the same
//! way for the `memify_pipeline` run of each memify-backed improve stage.
//!
//! Rust and Python share one SQLite file and either SDK may migrate it first,
//! so the column and the index are guarded as in
//! `m20261020_000001_pipeline_runs_user_id`.
//!
//! `text`, like every id column in this schema: it holds `uuid_hex`.
use sea_orm_migration::prelude::*;

use super::helpers::{add_column_if_missing, drop_column_if_present};

#[derive(DeriveMigrationName)]
pub struct Migration;

const TABLE: &str = "pipeline_runs";
const COLUMN: &str = "parent_operation_id";
/// SQLAlchemy's default name for a single-column index — Python's name.
const INDEX: &str = "ix_pipeline_runs_parent_operation_id";

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let column = ColumnDef::new(Alias::new(COLUMN)).text().null().to_owned();
        add_column_if_missing(manager, TABLE, column).await?;
        manager
            .create_index(
                Index::create()
                    .if_not_exists()
                    .name(INDEX)
                    .table(Alias::new(TABLE))
                    .col(Alias::new(COLUMN))
                    .to_owned(),
            )
            .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        // Index first, then column — the reverse of `up`.
        manager
            .drop_index(
                Index::drop()
                    .if_exists()
                    .name(INDEX)
                    .table(Alias::new(TABLE))
                    .to_owned(),
            )
            .await?;
        drop_column_if_present(manager, TABLE, COLUMN).await
    }
}
