use async_trait::async_trait;
use sea_orm::DatabaseConnection;
use sea_orm_migration::MigratorTrait;
use uuid::Uuid;

use chrono::{DateTime, Utc};

use crate::session_qa::migrator::SessionMigrator;
use crate::session_qa::{
    CaptureAdmission, CaptureDatasetSelector, CaptureEntryRow, CaptureIndexClaim,
    CaptureReceiptRow, CaptureScope, SessionQaPatch, SessionQaRow, SessionTraceRow, capture_ops,
    ops,
};
use crate::types::DatabaseError;

/// Session Q&A entries, agent trace steps and session-context rows kept in
/// the relational database (the `relational` session store).
///
/// `user_id: None` selects rows without a user filter on reads and deletes.
#[async_trait]
pub trait SessionQaDb: Send + Sync {
    /// Create the session tables if they do not exist. Idempotent; called by
    /// the session store before first use.
    async fn ensure_session_schema(&self) -> Result<(), DatabaseError>;

    /// Insert one Q&A entry with the given id.
    async fn create_session_qa_entry(
        &self,
        id: Uuid,
        session_id: &str,
        user_id: Option<&str>,
        question: &str,
        answer: &str,
        context: Option<&str>,
    ) -> Result<(), DatabaseError>;

    /// The newest `limit` entries of the session, oldest first.
    async fn latest_session_qa_entries(
        &self,
        session_id: &str,
        user_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<SessionQaRow>, DatabaseError>;

    /// Every entry of the session, oldest first.
    async fn all_session_qa_entries(
        &self,
        session_id: &str,
        user_id: Option<&str>,
    ) -> Result<Vec<SessionQaRow>, DatabaseError>;

    /// Delete the session's entries and context rows; returns
    /// the number of Q&A entries and context rows removed.
    async fn delete_session_qa(
        &self,
        session_id: &str,
        user_id: Option<&str>,
    ) -> Result<u64, DatabaseError>;

    /// Delete one entry; whether it existed.
    async fn delete_session_qa_entry(
        &self,
        session_id: &str,
        user_id: Option<&str>,
        qa_id: &str,
    ) -> Result<bool, DatabaseError>;

    /// Delete every entry and context row of every session.
    async fn delete_all_session_qa(&self) -> Result<(), DatabaseError>;

    /// Apply `patch` to one entry; whether it existed.
    async fn update_session_qa_entry(
        &self,
        session_id: &str,
        user_id: Option<&str>,
        qa_id: &str,
        patch: SessionQaPatch,
    ) -> Result<bool, DatabaseError>;

    /// Append one agent trace step; returns its `trace_id`.
    async fn save_session_trace_step(
        &self,
        user_id: &str,
        session_id: &str,
        step: SessionTraceRow,
    ) -> Result<String, DatabaseError>;

    /// The session's agent trace steps in insertion order.
    async fn read_session_trace_steps(
        &self,
        user_id: &str,
        session_id: &str,
    ) -> Result<Vec<SessionTraceRow>, DatabaseError>;

    /// How many agent trace steps the session has. The default reads them
    /// all; override it with a count query.
    async fn count_session_trace_steps(
        &self,
        user_id: &str,
        session_id: &str,
    ) -> Result<usize, DatabaseError> {
        Ok(self
            .read_session_trace_steps(user_id, session_id)
            .await?
            .len())
    }

    /// The session's newest `n` agent trace steps, oldest-first. The default
    /// reads them all and keeps the tail; override it with a limited query.
    async fn read_last_session_trace_steps(
        &self,
        user_id: &str,
        session_id: &str,
        n: usize,
    ) -> Result<Vec<SessionTraceRow>, DatabaseError> {
        let mut rows = self.read_session_trace_steps(user_id, session_id).await?;
        let drop = rows.len().saturating_sub(n);
        Ok(rows.split_off(drop))
    }

    /// Create or replace the session-context row keyed by `entry_id`;
    /// `payload` is the JSON-encoded row object.
    async fn create_session_context_entry(
        &self,
        session_id: &str,
        user_id: Option<&str>,
        entry_id: &str,
        payload: String,
    ) -> Result<(), DatabaseError>;

    /// The session's JSON-encoded context rows in insertion order.
    async fn session_context_entries(
        &self,
        session_id: &str,
        user_id: Option<&str>,
    ) -> Result<Vec<String>, DatabaseError>;

    /// Shallow-merge `merge` into the context row keyed by `entry_id`;
    /// whether it existed.
    async fn update_session_context_entry(
        &self,
        session_id: &str,
        user_id: Option<&str>,
        entry_id: &str,
        merge: &serde_json::Map<String, serde_json::Value>,
    ) -> Result<bool, DatabaseError>;

    /// One Q&A entry by id, if it exists. The default scans the session.
    async fn session_qa_entry(
        &self,
        session_id: &str,
        user_id: Option<&str>,
        qa_id: &str,
    ) -> Result<Option<SessionQaRow>, DatabaseError> {
        Ok(self
            .all_session_qa_entries(session_id, user_id)
            .await?
            .into_iter()
            .find(|row| row.id == qa_id))
    }

    // ── idempotent typed capture (`session_capture_receipts`) ──────────────

    /// Whether this backend implements the capture-receipt methods below
    /// (transactional admission, receipt lookup, indexing lease). `false` by
    /// default; the built-in SeaORM connection (SQLite, Postgres) says `true`.
    fn supports_capture(&self) -> bool {
        false
    }

    /// The caller's receipts for `(tenant, user, session, event)` under the
    /// dataset `selector` names (Python `find_capture`).
    async fn find_capture_receipts(
        &self,
        tenant_id: &str,
        user_id: &str,
        session_id: &str,
        client_event_id: &str,
        selector: &CaptureDatasetSelector,
    ) -> Result<Vec<CaptureReceiptRow>, DatabaseError> {
        let _ = (tenant_id, user_id, session_id, client_event_id, selector);
        Err(capture_unsupported())
    }

    /// Commit `receipt` and the session `entry` in one transaction, or return
    /// the receipt already stored under `receipt.scope` without writing
    /// (Python `store_capture`'s transaction).
    async fn admit_capture(
        &self,
        receipt: CaptureReceiptRow,
        entry: CaptureEntryRow,
    ) -> Result<CaptureAdmission, DatabaseError> {
        let _ = (receipt, entry);
        Err(capture_unsupported())
    }

    /// Try to take the receipt's QA indexing lease for `owner` until
    /// `lease_until` (epoch seconds); only an unindexed receipt whose lease
    /// expired at `now` can be claimed.
    async fn claim_capture_index(
        &self,
        scope: &CaptureScope,
        owner: &str,
        now: f64,
        lease_until: f64,
    ) -> Result<CaptureIndexClaim, DatabaseError> {
        let _ = (scope, owner, now, lease_until);
        Err(capture_unsupported())
    }

    /// End `owner`'s indexing lease, marking the receipt indexed when
    /// `indexed`.
    async fn finish_capture_index(
        &self,
        scope: &CaptureScope,
        owner: &str,
        indexed: bool,
    ) -> Result<(), DatabaseError> {
        let _ = (scope, owner, indexed);
        Err(capture_unsupported())
    }

    /// Delete receipts admitted before `created_before` whose indexing lease
    /// is not active at `now` (epoch seconds); returns how many.
    async fn sweep_capture_receipts(
        &self,
        created_before: DateTime<Utc>,
        now: f64,
    ) -> Result<u64, DatabaseError> {
        let _ = (created_before, now);
        Err(capture_unsupported())
    }

    /// Delete every receipt of `user_id` (account deletion); returns how many.
    async fn delete_capture_receipts_for_user(&self, user_id: &str) -> Result<u64, DatabaseError> {
        let _ = user_id;
        Err(capture_unsupported())
    }
}

#[async_trait]
impl SessionQaDb for DatabaseConnection {
    async fn ensure_session_schema(&self) -> Result<(), DatabaseError> {
        SessionMigrator::up(self, None)
            .await
            .map_err(|e| DatabaseError::QueryError(format!("session migration failed: {e}")))
    }

    async fn create_session_qa_entry(
        &self,
        id: Uuid,
        session_id: &str,
        user_id: Option<&str>,
        question: &str,
        answer: &str,
        context: Option<&str>,
    ) -> Result<(), DatabaseError> {
        ops::create_qa_entry(self, id, session_id, user_id, question, answer, context).await
    }

    async fn latest_session_qa_entries(
        &self,
        session_id: &str,
        user_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<SessionQaRow>, DatabaseError> {
        ops::get_latest_entries(self, session_id, user_id, limit).await
    }

    async fn all_session_qa_entries(
        &self,
        session_id: &str,
        user_id: Option<&str>,
    ) -> Result<Vec<SessionQaRow>, DatabaseError> {
        ops::get_all_entries(self, session_id, user_id).await
    }

    async fn delete_session_qa(
        &self,
        session_id: &str,
        user_id: Option<&str>,
    ) -> Result<u64, DatabaseError> {
        ops::delete_session(self, session_id, user_id).await
    }

    async fn delete_session_qa_entry(
        &self,
        session_id: &str,
        user_id: Option<&str>,
        qa_id: &str,
    ) -> Result<bool, DatabaseError> {
        ops::delete_qa_entry(self, session_id, user_id, qa_id).await
    }

    async fn delete_all_session_qa(&self) -> Result<(), DatabaseError> {
        ops::delete_all(self).await
    }

    async fn update_session_qa_entry(
        &self,
        session_id: &str,
        user_id: Option<&str>,
        qa_id: &str,
        patch: SessionQaPatch,
    ) -> Result<bool, DatabaseError> {
        ops::update_qa_entry(self, session_id, user_id, qa_id, patch).await
    }

    async fn save_session_trace_step(
        &self,
        user_id: &str,
        session_id: &str,
        step: SessionTraceRow,
    ) -> Result<String, DatabaseError> {
        ops::save_trace_step(self, user_id, session_id, step).await
    }

    async fn read_session_trace_steps(
        &self,
        user_id: &str,
        session_id: &str,
    ) -> Result<Vec<SessionTraceRow>, DatabaseError> {
        ops::read_trace_steps(self, user_id, session_id).await
    }

    async fn count_session_trace_steps(
        &self,
        user_id: &str,
        session_id: &str,
    ) -> Result<usize, DatabaseError> {
        ops::count_trace_steps(self, user_id, session_id).await
    }

    async fn read_last_session_trace_steps(
        &self,
        user_id: &str,
        session_id: &str,
        n: usize,
    ) -> Result<Vec<SessionTraceRow>, DatabaseError> {
        ops::read_last_trace_steps(self, user_id, session_id, n).await
    }

    async fn create_session_context_entry(
        &self,
        session_id: &str,
        user_id: Option<&str>,
        entry_id: &str,
        payload: String,
    ) -> Result<(), DatabaseError> {
        ops::create_context_entry(self, session_id, user_id, entry_id, payload).await
    }

    async fn session_context_entries(
        &self,
        session_id: &str,
        user_id: Option<&str>,
    ) -> Result<Vec<String>, DatabaseError> {
        ops::get_context_entries(self, session_id, user_id).await
    }

    async fn update_session_context_entry(
        &self,
        session_id: &str,
        user_id: Option<&str>,
        entry_id: &str,
        merge: &serde_json::Map<String, serde_json::Value>,
    ) -> Result<bool, DatabaseError> {
        ops::update_context_entry(self, session_id, user_id, entry_id, merge).await
    }
    async fn session_qa_entry(
        &self,
        session_id: &str,
        user_id: Option<&str>,
        qa_id: &str,
    ) -> Result<Option<SessionQaRow>, DatabaseError> {
        ops::get_qa_entry(self, session_id, user_id, qa_id).await
    }

    fn supports_capture(&self) -> bool {
        true
    }

    async fn find_capture_receipts(
        &self,
        tenant_id: &str,
        user_id: &str,
        session_id: &str,
        client_event_id: &str,
        selector: &CaptureDatasetSelector,
    ) -> Result<Vec<CaptureReceiptRow>, DatabaseError> {
        capture_ops::find_receipts(
            self,
            tenant_id,
            user_id,
            session_id,
            client_event_id,
            selector,
        )
        .await
    }

    async fn admit_capture(
        &self,
        receipt: CaptureReceiptRow,
        entry: CaptureEntryRow,
    ) -> Result<CaptureAdmission, DatabaseError> {
        capture_ops::admit(self, receipt, entry).await
    }

    async fn claim_capture_index(
        &self,
        scope: &CaptureScope,
        owner: &str,
        now: f64,
        lease_until: f64,
    ) -> Result<CaptureIndexClaim, DatabaseError> {
        capture_ops::claim_index(self, scope, owner, now, lease_until).await
    }

    async fn finish_capture_index(
        &self,
        scope: &CaptureScope,
        owner: &str,
        indexed: bool,
    ) -> Result<(), DatabaseError> {
        capture_ops::finish_index(self, scope, owner, indexed).await
    }

    async fn sweep_capture_receipts(
        &self,
        created_before: DateTime<Utc>,
        now: f64,
    ) -> Result<u64, DatabaseError> {
        capture_ops::sweep(self, created_before, now).await
    }

    async fn delete_capture_receipts_for_user(&self, user_id: &str) -> Result<u64, DatabaseError> {
        capture_ops::delete_for_user(self, user_id).await
    }
}

fn capture_unsupported() -> DatabaseError {
    DatabaseError::QueryError(
        "idempotent capture is not supported by this session database".to_string(),
    )
}
