use std::collections::HashMap;

use async_trait::async_trait;

use crate::capture::CaptureStore;
use crate::context_entry::SessionContextRow;
use crate::error::SessionError;
use crate::types::{SessionQAEntry, SessionTraceStep, UsedGraphElementIds};

/// Partial update DTO for a QA entry.
///
/// - Outer `None` means "leave field unchanged".
/// - `Some(None)` means "clear the field".
/// - `Some(Some(value))` means "set the field to this value".
///
/// For non-optional fields (`question`, `answer`) the outer `Option` controls
/// whether an update is applied.
///
/// `memify_metadata` is merged, not replaced: `Some(Some(map))` overlays
/// `map`'s keys on the stored ones (Python's `update_qa`), so each improve
/// stage passes only its own flags. Values must be a bool, an integer, a
/// string or a list of strings to stay readable by Python.
#[derive(Debug, Clone, Default)]
pub struct SessionQAUpdate {
    pub question: Option<String>,
    pub answer: Option<String>,
    pub context: Option<Option<String>>,
    pub feedback_text: Option<Option<String>>,
    pub feedback_score: Option<Option<i32>>,
    pub used_graph_element_ids: Option<Option<UsedGraphElementIds>>,
    pub used_session_context_ids: Option<Option<Vec<String>>>,
    pub memify_metadata: Option<Option<HashMap<String, serde_json::Value>>>,
}

/// Abstraction over session Q&A storage backends (SQLite, Redis, filesystem, etc.).
///
/// Analogous to Python's `CacheDBInterface`. All backends implement this trait.
#[async_trait]
pub trait SessionStore: Send + Sync {
    /// Whether this store keeps anything (Python's
    /// `SessionManager.is_available`). `false` only for
    /// [`crate::DisabledSessionStore`], the store selected while session
    /// memory is switched off; callers that would do work only to store it
    /// in a session check this first.
    fn is_available(&self) -> bool {
        true
    }

    /// The idempotent-capture side of this store, when it can commit a
    /// capture receipt and the session entry in one transaction (Python's
    /// SQL cache). `None` — the default — on every other store: a capture
    /// request must then fail explicitly, never fall back to a plain write.
    fn capture_store(&self) -> Option<&dyn CaptureStore> {
        None
    }

    /// Store a Q&A entry in the session. Returns the generated `qa_id`.
    async fn create_qa_entry(
        &self,
        session_id: &str,
        user_id: Option<&str>,
        question: &str,
        answer: &str,
        context: Option<&str>,
    ) -> Result<String, SessionError>;

    /// Retrieve the most recent `last_n` Q&A entries for a session, ordered oldest-first.
    async fn get_latest_qa_entries(
        &self,
        session_id: &str,
        user_id: Option<&str>,
        last_n: usize,
    ) -> Result<Vec<SessionQAEntry>, SessionError>;

    /// Retrieve all Q&A entries for a session, ordered oldest-first.
    async fn get_all_qa_entries(
        &self,
        session_id: &str,
        user_id: Option<&str>,
    ) -> Result<Vec<SessionQAEntry>, SessionError>;

    /// Delete all entries for a session, its session-context rows and trace
    /// steps included. Returns `true` if the session existed (any of them
    /// was stored).
    async fn delete_session(
        &self,
        session_id: &str,
        user_id: Option<&str>,
    ) -> Result<bool, SessionError>;

    /// Delete a single Q&A entry by id. Returns `true` if found and deleted.
    async fn delete_qa_entry(
        &self,
        session_id: &str,
        user_id: Option<&str>,
        qa_id: &str,
    ) -> Result<bool, SessionError>;

    /// Delete ALL session data across all users and sessions.
    /// Equivalent to Python's `CacheDBInterface.prune()`.
    async fn prune(&self) -> Result<(), SessionError>;

    /// Update fields on a QA entry. Only non-`None` fields in `updates` are applied.
    /// Returns `true` if the entry was found and updated.
    async fn update_qa_entry(
        &self,
        session_id: &str,
        user_id: Option<&str>,
        qa_id: &str,
        updates: SessionQAUpdate,
    ) -> Result<bool, SessionError>;

    /// Append one agent-trace step to the session's trace list.
    ///
    /// Returns the persisted `trace_id` (caller-provided — `SessionManager`
    /// generates it via UUID4 before invoking).
    ///
    /// Default impl returns `SessionError::StoreError` so backends that have
    /// not been updated to support trace steps still compile. The fs / redis /
    /// sea-orm backends override this with a real implementation.
    async fn save_trace_step(
        &self,
        user_id: &str,
        session_id: &str,
        step: SessionTraceStep,
    ) -> Result<String, SessionError> {
        let _ = (user_id, session_id, step);
        Err(SessionError::StoreError(
            "save_trace_step not implemented for this backend".into(),
        ))
    }

    /// Retrieve agent-trace steps for the given session (oldest-first).
    ///
    /// `SessionManager::get_agent_trace_session` performs `last_n` slicing on
    /// top of the returned list. Default impl returns `SessionError::StoreError`.
    async fn read_trace_steps(
        &self,
        user_id: &str,
        session_id: &str,
    ) -> Result<Vec<SessionTraceStep>, SessionError> {
        let _ = (user_id, session_id);
        Err(SessionError::StoreError(
            "read_trace_steps not implemented for this backend".into(),
        ))
    }

    /// How many agent-trace steps the session has (Python's
    /// `get_agent_trace_count`). The default reads them all; the Redis and
    /// relational stores override it with a count.
    async fn count_trace_steps(
        &self,
        user_id: &str,
        session_id: &str,
    ) -> Result<usize, SessionError> {
        Ok(self.read_trace_steps(user_id, session_id).await?.len())
    }

    /// The session's newest `n` agent-trace steps, oldest-first (Python's
    /// `get_agent_trace_session(last_n=n)`). The default reads them all and
    /// keeps the tail; the Redis and relational stores read only `n`.
    async fn read_last_trace_steps(
        &self,
        user_id: &str,
        session_id: &str,
        n: usize,
    ) -> Result<Vec<SessionTraceStep>, SessionError> {
        let mut steps = self.read_trace_steps(user_id, session_id).await?;
        let drop = steps.len().saturating_sub(n);
        Ok(steps.split_off(drop))
    }

    /// Append one session-context row (a JSON object carrying a `"kind"`
    /// field) to the session's context list. Python's
    /// `create_session_context_entry`: the relational store upserts on the
    /// row's `"id"` (last writer wins), the fs and Redis stores append.
    ///
    /// The caller validates the row; the store keeps it as-is. Default impl
    /// returns `SessionError::StoreError`, like the trace-step methods.
    async fn create_session_context_entry(
        &self,
        session_id: &str,
        user_id: Option<&str>,
        entry: SessionContextRow,
    ) -> Result<(), SessionError> {
        let _ = (session_id, user_id, entry);
        Err(SessionError::StoreError(
            "create_session_context_entry not implemented for this backend".into(),
        ))
    }

    /// Every stored session-context row of the session (all kinds), oldest
    /// first. Default impl returns `SessionError::StoreError`.
    async fn get_session_context_entries(
        &self,
        session_id: &str,
        user_id: Option<&str>,
    ) -> Result<Vec<SessionContextRow>, SessionError> {
        let _ = (session_id, user_id);
        Err(SessionError::StoreError(
            "get_session_context_entries not implemented for this backend".into(),
        ))
    }

    /// Shallow-merge `merge` into the session-context row whose `"id"` is
    /// `entry_id`. Returns `false` when no such row exists. Default impl
    /// returns `SessionError::StoreError`.
    async fn update_session_context_entry(
        &self,
        session_id: &str,
        user_id: Option<&str>,
        entry_id: &str,
        merge: SessionContextRow,
    ) -> Result<bool, SessionError> {
        let _ = (session_id, user_id, entry_id, merge);
        Err(SessionError::StoreError(
            "update_session_context_entry not implemented for this backend".into(),
        ))
    }
}
