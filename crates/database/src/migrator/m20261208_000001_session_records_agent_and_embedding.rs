//! Adds `session_records.agent_id` (plus its index), `embedding_tokens` and
//! `embedding_cost_usd` (SDK-1884).
//!
//! Python added the same columns in two alembic revisions:
//!
//! * `a7c2e9f4b8d1` (`cognee/alembic/versions/a7c2e9f4b8d1_add_session_records_agent_id.py`):
//!   nullable `agent_id` (`sa.String()`) and the index
//!   `ix_session_records_agent_id`, each added only when missing. It is the
//!   agent-connection id a session is attributed to, a registry string rather
//!   than a UUID.
//! * `d4a8e2f6b1c9` (`cognee/alembic/versions/d4a8e2f6b1c9_add_embedding_token_usage.py`):
//!   `embedding_tokens INTEGER NOT NULL DEFAULT 0` and
//!   `embedding_cost_usd FLOAT NOT NULL DEFAULT 0`, kept apart from the LLM
//!   counters. The default is right for existing rows: embeddings were never
//!   counted before.
//!
//! The same revision also adds `pipeline_runs.embedding_tokens` and
//! `session_model_usage.kind`; those belong to session usage tracking
//! (SDK-2019) and are not added here.
//!
//! Rust and Python share one database and either SDK may migrate it first, so
//! every column goes through [`add_column_if_missing`], which also fails on a
//! nullability mismatch, and the index is created only if missing. Types
//! follow Python's DDL so the Postgres type check accepts a database Python
//! created: `varchar` for `sa.String()`, `integer`, and `double precision`
//! for `sa.Float()` (what Postgres makes of `FLOAT`, and the type of the
//! existing `cost_usd`).
use sea_orm_migration::prelude::*;

use super::helpers::{add_column_if_missing, drop_column_if_present};

#[derive(DeriveMigrationName)]
pub struct Migration;

const TABLE: &str = "session_records";
const AGENT_ID: &str = "agent_id";
const EMBEDDING_TOKENS: &str = "embedding_tokens";
const EMBEDDING_COST_USD: &str = "embedding_cost_usd";
/// SQLAlchemy's default name for a single-column index — Python's name.
const AGENT_ID_INDEX: &str = "ix_session_records_agent_id";

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let agent_id = ColumnDef::new(Alias::new(AGENT_ID))
            .string()
            .null()
            .to_owned();
        add_column_if_missing(manager, TABLE, agent_id).await?;
        manager
            .create_index(
                Index::create()
                    .if_not_exists()
                    .name(AGENT_ID_INDEX)
                    .table(Alias::new(TABLE))
                    .col(Alias::new(AGENT_ID))
                    .to_owned(),
            )
            .await?;

        let embedding_tokens = ColumnDef::new(Alias::new(EMBEDDING_TOKENS))
            .integer()
            .not_null()
            .default(0)
            .to_owned();
        add_column_if_missing(manager, TABLE, embedding_tokens).await?;

        let embedding_cost_usd = ColumnDef::new(Alias::new(EMBEDDING_COST_USD))
            .double()
            .not_null()
            .default(0.0)
            .to_owned();
        add_column_if_missing(manager, TABLE, embedding_cost_usd).await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        // The reverse of `up`: the index goes before its column.
        drop_column_if_present(manager, TABLE, EMBEDDING_COST_USD).await?;
        drop_column_if_present(manager, TABLE, EMBEDDING_TOKENS).await?;
        manager
            .drop_index(
                Index::drop()
                    .if_exists()
                    .name(AGENT_ID_INDEX)
                    .table(Alias::new(TABLE))
                    .to_owned(),
            )
            .await?;
        drop_column_if_present(manager, TABLE, AGENT_ID).await
    }
}
