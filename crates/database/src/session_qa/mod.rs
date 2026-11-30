//! Session Q&A storage on the relational database: the `session_qa_entries`,
//! `session_trace_steps` and `session_context_entries` tables, behind
//! [`SessionQaDb`](crate::SessionQaDb).
//!
//! The tables have their own migration chain (`seaql_session_migrations`), run
//! by [`SessionQaDb::ensure_session_schema`](crate::SessionQaDb::ensure_session_schema)
//! only when a relational session store is used, not by the generic
//! [`initialize`](crate::initialize).
//!
//! The row types carry JSON-encoded columns as strings; the session store owns
//! their typed form.
//!
//! `session_capture_receipts` (same migration chain) holds the receipts of
//! idempotent typed capture (`client_event_id` on `/remember/entry`); see
//! [`CaptureScope`] and the `*capture*` methods of
//! [`SessionQaDb`](crate::SessionQaDb).

use chrono::{DateTime, Utc};

pub(crate) mod capture_ops;
pub(crate) mod entity;
pub(crate) mod migrator;
pub(crate) mod ops;

/// One `session_qa_entries` row.
#[derive(Debug, Clone, PartialEq)]
pub struct SessionQaRow {
    /// Simple-format UUID.
    pub id: String,
    pub session_id: String,
    pub user_id: Option<String>,
    pub question: String,
    pub answer: String,
    pub context: Option<String>,
    pub created_at: DateTime<Utc>,
    pub feedback_text: Option<String>,
    pub feedback_score: Option<i32>,
    /// JSON-encoded used graph element ids.
    pub used_graph_element_ids: Option<String>,
    pub used_session_context_ids: Option<String>,
    /// JSON-encoded memify metadata map.
    pub memify_metadata: Option<String>,
}

/// Field updates for one Q&A entry. `None` leaves a field unchanged; for the
/// nullable fields `Some(None)` clears it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SessionQaPatch {
    pub question: Option<String>,
    pub answer: Option<String>,
    pub context: Option<Option<String>>,
    pub feedback_text: Option<Option<String>>,
    pub feedback_score: Option<Option<i32>>,
    /// JSON-encoded used graph element ids.
    pub used_graph_element_ids: Option<Option<String>>,
    pub used_session_context_ids: Option<Option<String>>,
    /// JSON-encoded memify metadata map.
    pub memify_metadata: Option<Option<String>>,
}

/// One `session_trace_steps` row (without the store-assigned `seq` and
/// timestamp).
#[derive(Debug, Clone, PartialEq)]
pub struct SessionTraceRow {
    pub trace_id: String,
    pub origin_function: String,
    pub status: String,
    pub memory_query: String,
    pub memory_context: String,
    /// JSON-encoded method parameters.
    pub method_params: String,
    /// JSON-encoded return value.
    pub method_return_value: Option<String>,
    pub error_message: String,
    pub session_feedback: String,
}

/// The scoped key of one capture receipt: tenant (`""` without one), user,
/// resolved dataset UUID, session and client event id. Python's
/// `cache_capture_receipts` primary key.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CaptureScope {
    pub tenant_id: String,
    pub user_id: String,
    pub dataset_id: String,
    pub session_id: String,
    pub client_event_id: String,
}

/// How a retry names the dataset its receipt was admitted under.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CaptureDatasetSelector {
    /// The original dataset UUID (hyphenated).
    Id(String),
    /// The dataset name recorded at admission — it still matches after the
    /// dataset was renamed or deleted.
    Name(String),
}

/// One stored capture receipt.
#[derive(Debug, Clone, PartialEq)]
pub struct CaptureReceiptRow {
    pub scope: CaptureScope,
    pub dataset_name: String,
    pub payload_hash: String,
    /// JSON-encoded receipt object (the response metadata).
    pub receipt: String,
    /// Whether the entry's QA indexing finished (always `true` for traces).
    pub indexed: bool,
}

/// The session entry a first admission writes in the receipt's transaction.
#[derive(Debug, Clone, PartialEq)]
pub enum CaptureEntryRow {
    /// A `session_qa_entries` row with the receipt's stable entry id.
    Qa {
        id: uuid::Uuid,
        question: String,
        answer: String,
        context: Option<String>,
        feedback_text: Option<String>,
        feedback_score: Option<i32>,
        /// JSON-encoded used graph element ids.
        used_graph_element_ids: Option<String>,
    },
    /// A `session_trace_steps` row whose `trace_id` is the receipt's entry id.
    Trace(SessionTraceRow),
}

/// What [`SessionQaDb::admit_capture`](crate::SessionQaDb::admit_capture)
/// did.
#[derive(Debug, Clone, PartialEq)]
pub enum CaptureAdmission {
    /// The receipt and the entry were committed together by this call.
    Admitted,
    /// A receipt with this scope already existed; nothing was written.
    Existing(CaptureReceiptRow),
}

/// The outcome of one attempt to claim a receipt's QA indexing lease.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CaptureIndexClaim {
    /// This caller now holds the lease.
    pub acquired: bool,
    /// The receipt's indexing has finished, or the receipt is gone (pruned,
    /// swept or deleted with its user) — nothing is left to index either way.
    pub done: bool,
}
