//! Capture-receipt operations on `session_capture_receipts`: the atomic
//! admission (receipt + session entry in one transaction), receipt lookup,
//! the QA indexing lease, the retention sweep and the per-user cleanup.
//! Python: `cognee/infrastructure/databases/cache/sql/capture.py` and
//! `SqlCacheAdapter` (`_maybe_purge_expired`, `delete_capture_receipts_for_user`).

use chrono::{DateTime, Utc};
use sea_orm::sea_query::{Expr, OnConflict};
use sea_orm::{
    ActiveModelTrait, ActiveValue::Set, ColumnTrait, ConnectionTrait, DatabaseConnection,
    EntityTrait, QueryFilter, TransactionTrait,
};

use super::entity::capture_receipt as receipts;
use super::entity::{self};
use super::{
    CaptureAdmission, CaptureDatasetSelector, CaptureEntryRow, CaptureIndexClaim,
    CaptureReceiptRow, CaptureScope,
};
use crate::types::DatabaseError;

fn map_db_err(e: sea_orm::DbErr) -> DatabaseError {
    DatabaseError::QueryError(e.to_string())
}

fn scope_filter<Q: QueryFilter>(query: Q, scope: &CaptureScope) -> Q {
    query
        .filter(receipts::Column::TenantId.eq(scope.tenant_id.as_str()))
        .filter(receipts::Column::UserId.eq(scope.user_id.as_str()))
        .filter(receipts::Column::DatasetId.eq(scope.dataset_id.as_str()))
        .filter(receipts::Column::SessionId.eq(scope.session_id.as_str()))
        .filter(receipts::Column::ClientEventId.eq(scope.client_event_id.as_str()))
}

fn to_row(m: receipts::Model) -> CaptureReceiptRow {
    CaptureReceiptRow {
        scope: CaptureScope {
            tenant_id: m.tenant_id,
            user_id: m.user_id,
            dataset_id: m.dataset_id,
            session_id: m.session_id,
            client_event_id: m.client_event_id,
        },
        dataset_name: m.dataset_name,
        payload_hash: m.payload_hash,
        receipt: m.receipt,
        indexed: m.indexed,
    }
}

/// The caller's receipts for `(tenant, user, session, event)` under the
/// dataset `selector` names. More than one row only for a name shared by
/// several admitted datasets.
pub async fn find_receipts(
    db: &DatabaseConnection,
    tenant_id: &str,
    user_id: &str,
    session_id: &str,
    client_event_id: &str,
    selector: &CaptureDatasetSelector,
) -> Result<Vec<CaptureReceiptRow>, DatabaseError> {
    let mut query = receipts::Entity::find()
        .filter(receipts::Column::TenantId.eq(tenant_id))
        .filter(receipts::Column::UserId.eq(user_id))
        .filter(receipts::Column::SessionId.eq(session_id))
        .filter(receipts::Column::ClientEventId.eq(client_event_id));
    query = match selector {
        CaptureDatasetSelector::Id(id) => query.filter(receipts::Column::DatasetId.eq(id.as_str())),
        CaptureDatasetSelector::Name(name) => {
            query.filter(receipts::Column::DatasetName.eq(name.as_str()))
        }
    };
    let rows = query.all(db).await.map_err(map_db_err)?;
    Ok(rows.into_iter().map(to_row).collect())
}

/// Commit the receipt and the session entry in one transaction, or return the
/// receipt already stored under the scope without writing anything.
///
/// The receipt `INSERT … ON CONFLICT DO NOTHING` is the transaction's first
/// statement, so on SQLite it takes the write lock before any read (a
/// deferred transaction that read first could not upgrade under a concurrent
/// writer), and on Postgres a concurrent admission of the same scope waits on
/// the uncommitted key and then sees the committed receipt.
pub async fn admit(
    db: &DatabaseConnection,
    receipt: CaptureReceiptRow,
    entry: CaptureEntryRow,
) -> Result<CaptureAdmission, DatabaseError> {
    let txn = db.begin().await.map_err(map_db_err)?;
    let scope = receipt.scope.clone();
    let model = receipts::ActiveModel {
        tenant_id: Set(scope.tenant_id.clone()),
        user_id: Set(scope.user_id.clone()),
        dataset_id: Set(scope.dataset_id.clone()),
        session_id: Set(scope.session_id.clone()),
        client_event_id: Set(scope.client_event_id.clone()),
        dataset_name: Set(receipt.dataset_name),
        payload_hash: Set(receipt.payload_hash),
        receipt: Set(receipt.receipt),
        indexed: Set(receipt.indexed),
        index_owner: Set(None),
        index_lease_until: Set(0.0),
        created_at: Set(Utc::now()),
    };
    let inserted = receipts::Entity::insert(model)
        .on_conflict(
            OnConflict::columns([
                receipts::Column::TenantId,
                receipts::Column::UserId,
                receipts::Column::DatasetId,
                receipts::Column::SessionId,
                receipts::Column::ClientEventId,
            ])
            .do_nothing()
            .to_owned(),
        )
        .exec_without_returning(&txn)
        .await
        .map_err(map_db_err)?;
    if inserted == 0 {
        let existing = scope_filter(receipts::Entity::find(), &scope)
            .one(&txn)
            .await
            .map_err(map_db_err)?
            .ok_or_else(|| {
                DatabaseError::QueryError(
                    "capture receipt conflicted but cannot be read back".to_string(),
                )
            })?;
        txn.commit().await.map_err(map_db_err)?;
        return Ok(CaptureAdmission::Existing(to_row(existing)));
    }
    match entry {
        CaptureEntryRow::Qa {
            id,
            question,
            answer,
            context,
            feedback_text,
            feedback_score,
            used_graph_element_ids,
        } => {
            // The entry id is derived from the capture scope, so a row with it
            // is this event's own entry, left behind after its receipt was
            // swept or pruned while the session row stayed (Rust session rows
            // have no TTL). Count it as stored rather than failing every retry
            // on the primary key.
            let id = id.simple().to_string();
            if entity::Entity::find_by_id(id.clone())
                .one(&txn)
                .await
                .map_err(map_db_err)?
                .is_some()
            {
                txn.commit().await.map_err(map_db_err)?;
                return Ok(CaptureAdmission::Admitted);
            }
            entity::ActiveModel {
                id: Set(id),
                session_id: Set(scope.session_id.clone()),
                user_id: Set(Some(scope.user_id.clone())),
                question: Set(question),
                answer: Set(answer),
                context: Set(context),
                created_at: Set(Utc::now()),
                feedback_text: Set(feedback_text),
                feedback_score: Set(feedback_score),
                used_graph_element_ids: Set(used_graph_element_ids),
                used_session_context_ids: Set(None),
                memify_metadata: Set(None),
            }
            .insert(&txn)
            .await
            .map_err(map_db_err)?;
        }
        CaptureEntryRow::Trace(step) => {
            // As for QA above: an existing step with the scope-derived id is
            // this event's own.
            if entity::trace_step::Entity::find_by_id(step.trace_id.clone())
                .one(&txn)
                .await
                .map_err(map_db_err)?
                .is_none()
            {
                super::ops::insert_trace_step(&txn, &scope.user_id, &scope.session_id, step)
                    .await?;
            }
        }
    }
    txn.commit().await.map_err(map_db_err)?;
    Ok(CaptureAdmission::Admitted)
}

/// Try to take the scope's indexing lease until `lease_until` (epoch
/// seconds): only an unindexed receipt whose lease expired at `now` can be
/// claimed. Also reports whether indexing is already done.
pub async fn claim_index(
    db: &DatabaseConnection,
    scope: &CaptureScope,
    owner: &str,
    now: f64,
    lease_until: f64,
) -> Result<CaptureIndexClaim, DatabaseError> {
    let txn = db.begin().await.map_err(map_db_err)?;
    let claimed = scope_filter(receipts::Entity::update_many(), scope)
        .filter(receipts::Column::Indexed.eq(false))
        .filter(receipts::Column::IndexLeaseUntil.lte(now))
        .col_expr(receipts::Column::IndexOwner, Expr::value(owner))
        .col_expr(receipts::Column::IndexLeaseUntil, Expr::value(lease_until))
        .exec(&txn)
        .await
        .map_err(map_db_err)?;
    let current = scope_filter(receipts::Entity::find(), scope)
        .one(&txn)
        .await
        .map_err(map_db_err)?;
    txn.commit().await.map_err(map_db_err)?;
    Ok(CaptureIndexClaim {
        acquired: claimed.rows_affected > 0,
        done: current.is_none_or(|m| m.indexed),
    })
}

/// End `owner`'s lease: mark the receipt indexed when `indexed`, else only
/// release the lease so the next retry claims it at once. A lease that
/// expired and was taken over by another owner is left alone.
pub async fn finish_index(
    db: &DatabaseConnection,
    scope: &CaptureScope,
    owner: &str,
    indexed: bool,
) -> Result<(), DatabaseError> {
    let mut update = scope_filter(receipts::Entity::update_many(), scope)
        .filter(receipts::Column::IndexOwner.eq(owner))
        .col_expr(
            receipts::Column::IndexOwner,
            Expr::value(Option::<String>::None),
        )
        .col_expr(receipts::Column::IndexLeaseUntil, Expr::value(0.0_f64));
    if indexed {
        update = update.col_expr(receipts::Column::Indexed, Expr::value(true));
    }
    update.exec(db).await.map_err(map_db_err)?;
    Ok(())
}

/// Delete receipts admitted before `created_before` whose indexing lease is
/// not active at `now` (epoch seconds). Returns the number removed.
pub async fn sweep(
    db: &DatabaseConnection,
    created_before: DateTime<Utc>,
    now: f64,
) -> Result<u64, DatabaseError> {
    let result = receipts::Entity::delete_many()
        .filter(receipts::Column::CreatedAt.lt(created_before))
        .filter(receipts::Column::IndexLeaseUntil.lte(now))
        .exec(db)
        .await
        .map_err(map_db_err)?;
    Ok(result.rows_affected)
}

/// Delete every receipt of `user_id` (account deletion).
pub async fn delete_for_user(db: &DatabaseConnection, user_id: &str) -> Result<u64, DatabaseError> {
    let result = receipts::Entity::delete_many()
        .filter(receipts::Column::UserId.eq(user_id))
        .exec(db)
        .await
        .map_err(map_db_err)?;
    Ok(result.rows_affected)
}

/// Delete every receipt (prune).
pub async fn delete_all<C: ConnectionTrait>(db: &C) -> Result<(), DatabaseError> {
    receipts::Entity::delete_many()
        .exec(db)
        .await
        .map_err(map_db_err)?;
    Ok(())
}
