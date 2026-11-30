//! `session_capture_receipts`: the typed-capture receipts of
//! `POST /api/v1/remember/entry` with a `client_event_id` (Python's
//! `cache_capture_receipts`, `cognee/infrastructure/databases/cache/sql/tables.py`).
//!
//! One row per `(tenant_id, user_id, dataset_id, session_id, client_event_id)`
//! — the composite primary key is the scoped uniqueness the capture contract
//! promises, and the admission `INSERT … ON CONFLICT DO NOTHING` targets it.
//! A row holds the normalized payload hash and the JSON-encoded receipt (the
//! response metadata), never the captured text. `dataset_name` is promoted
//! from the receipt so a retry by name finds the receipt without a JSON path
//! query. `indexed` / `index_owner` / `index_lease_until` (epoch seconds) are
//! the QA indexing lease. The throttled sweep removes receipts 90 days after
//! `created_at`. Unlike Python, whose session rows expire with the session
//! TTL, Rust session rows have no TTL and can outlive their receipt; a later
//! retry of the same event then finds its own entry (same scope-derived id)
//! and counts it as stored instead of failing on the primary key.
//!
//! The tenant column is never NULL — a tenant-less user is `""`, as in Python —
//! because SQL treats NULLs as distinct and a NULL key would escape the key.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .create_table(
                Table::create()
                    .table(SessionCaptureReceipts::Table)
                    .if_not_exists()
                    .col(
                        ColumnDef::new(SessionCaptureReceipts::TenantId)
                            .text()
                            .not_null(),
                    )
                    .col(
                        ColumnDef::new(SessionCaptureReceipts::UserId)
                            .text()
                            .not_null(),
                    )
                    .col(
                        ColumnDef::new(SessionCaptureReceipts::DatasetId)
                            .text()
                            .not_null(),
                    )
                    .col(
                        ColumnDef::new(SessionCaptureReceipts::SessionId)
                            .text()
                            .not_null(),
                    )
                    .col(
                        ColumnDef::new(SessionCaptureReceipts::ClientEventId)
                            .text()
                            .not_null(),
                    )
                    .col(
                        ColumnDef::new(SessionCaptureReceipts::DatasetName)
                            .text()
                            .not_null(),
                    )
                    .col(
                        ColumnDef::new(SessionCaptureReceipts::PayloadHash)
                            .text()
                            .not_null(),
                    )
                    .col(
                        ColumnDef::new(SessionCaptureReceipts::Receipt)
                            .text()
                            .not_null(),
                    )
                    .col(
                        ColumnDef::new(SessionCaptureReceipts::Indexed)
                            .boolean()
                            .not_null()
                            .default(false),
                    )
                    .col(ColumnDef::new(SessionCaptureReceipts::IndexOwner).text())
                    .col(
                        ColumnDef::new(SessionCaptureReceipts::IndexLeaseUntil)
                            .double()
                            .not_null()
                            .default(0.0),
                    )
                    .col(
                        ColumnDef::new(SessionCaptureReceipts::CreatedAt)
                            .timestamp_with_time_zone()
                            .not_null(),
                    )
                    .primary_key(
                        Index::create()
                            .col(SessionCaptureReceipts::TenantId)
                            .col(SessionCaptureReceipts::UserId)
                            .col(SessionCaptureReceipts::DatasetId)
                            .col(SessionCaptureReceipts::SessionId)
                            .col(SessionCaptureReceipts::ClientEventId),
                    )
                    .to_owned(),
            )
            .await?;
        manager
            .create_index(
                Index::create()
                    .name("idx_session_capture_created")
                    .table(SessionCaptureReceipts::Table)
                    .if_not_exists()
                    .col(SessionCaptureReceipts::CreatedAt)
                    .to_owned(),
            )
            .await?;
        manager
            .create_index(
                Index::create()
                    .name("idx_session_capture_user")
                    .table(SessionCaptureReceipts::Table)
                    .if_not_exists()
                    .col(SessionCaptureReceipts::UserId)
                    .to_owned(),
            )
            .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .drop_table(
                Table::drop()
                    .table(SessionCaptureReceipts::Table)
                    .to_owned(),
            )
            .await
    }
}

#[derive(DeriveIden)]
enum SessionCaptureReceipts {
    Table,
    TenantId,
    UserId,
    DatasetId,
    SessionId,
    ClientEventId,
    DatasetName,
    PayloadHash,
    Receipt,
    Indexed,
    IndexOwner,
    IndexLeaseUntil,
    CreatedAt,
}
