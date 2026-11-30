use sea_orm::entity::prelude::*;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel, Serialize, Deserialize)]
#[sea_orm(table_name = "session_qa_entries")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub id: String,
    pub session_id: String,
    pub user_id: Option<String>,
    pub question: String,
    #[sea_orm(column_type = "Text")]
    pub answer: String,
    #[sea_orm(column_type = "Text", nullable)]
    pub context: Option<String>,
    pub created_at: DateTimeUtc,
    /// User feedback text.
    #[sea_orm(column_type = "Text", nullable)]
    pub feedback_text: Option<String>,
    /// User feedback score (1-5).
    pub feedback_score: Option<i32>,
    /// JSON-serialised `UsedGraphElementIds`.
    #[sea_orm(column_type = "Text", nullable)]
    pub used_graph_element_ids: Option<String>,
    pub used_session_context_ids: Option<String>,
    /// JSON-serialised `HashMap<String, serde_json::Value>`.
    #[sea_orm(column_type = "Text", nullable)]
    pub memify_metadata: Option<String>,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}

/// Entity for the `session_trace_steps` table — agent trace steps persisted
/// alongside Q&A entries; mirrors Python's `SessionAgentTraceEntry`.
pub mod trace_step {
    use sea_orm::entity::prelude::*;
    use serde::{Deserialize, Serialize};

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel, Serialize, Deserialize)]
    #[sea_orm(table_name = "session_trace_steps")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub trace_id: String,
        pub user_id: String,
        pub session_id: String,
        /// Monotonically-increasing sequence assigned at insert time. Used to
        /// guarantee stable insertion-order reads even when multiple inserts
        /// share a `created_at` timestamp.
        pub seq: i64,
        pub created_at: DateTimeUtc,
        pub origin_function: String,
        pub status: String,
        #[sea_orm(column_type = "Text")]
        pub memory_query: String,
        #[sea_orm(column_type = "Text")]
        pub memory_context: String,
        /// JSON-encoded `serde_json::Value` (default `{}`).
        #[sea_orm(column_type = "Text")]
        pub method_params: String,
        /// JSON-encoded optional `serde_json::Value`.
        #[sea_orm(column_type = "Text", nullable)]
        pub method_return_value: Option<String>,
        #[sea_orm(column_type = "Text")]
        pub error_message: String,
        #[sea_orm(column_type = "Text")]
        pub session_feedback: String,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

/// Entity for the `session_context_entries` table — session-scoped context
/// rows (guidance entries and internal state rows); mirrors Python's
/// `cache_session_context`.
pub mod context_entry {
    use sea_orm::entity::prelude::*;
    use serde::{Deserialize, Serialize};

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel, Serialize, Deserialize)]
    #[sea_orm(table_name = "session_context_entries")]
    pub struct Model {
        /// Store-generated row id (UUID4).
        #[sea_orm(primary_key, auto_increment = false)]
        pub id: String,
        pub session_id: String,
        /// The owning user; `"default"` for a session without one.
        pub user_id: String,
        /// The payload's `"id"`, promoted so updates target one row.
        pub entry_id: String,
        /// Per-session insertion sequence; reads are ordered by it.
        pub seq: i64,
        /// JSON-encoded row object.
        #[sea_orm(column_type = "Text")]
        pub payload: String,
        pub created_at: DateTimeUtc,
        pub updated_at: DateTimeUtc,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

/// Entity for the `session_capture_receipts` table — the typed-capture
/// receipts (Python's `cache_capture_receipts`). Holds a payload hash and the
/// JSON-encoded response metadata, never the captured text.
pub mod capture_receipt {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    #[sea_orm(table_name = "session_capture_receipts")]
    pub struct Model {
        /// The caller's tenant; `""` for a tenant-less user.
        #[sea_orm(primary_key, auto_increment = false)]
        pub tenant_id: String,
        #[sea_orm(primary_key, auto_increment = false)]
        pub user_id: String,
        /// The resolved dataset UUID (hyphenated).
        #[sea_orm(primary_key, auto_increment = false)]
        pub dataset_id: String,
        #[sea_orm(primary_key, auto_increment = false)]
        pub session_id: String,
        #[sea_orm(primary_key, auto_increment = false)]
        pub client_event_id: String,
        /// The dataset name recorded at admission (a retry by name matches it).
        pub dataset_name: String,
        pub payload_hash: String,
        /// JSON-encoded receipt object.
        #[sea_orm(column_type = "Text")]
        pub receipt: String,
        pub indexed: bool,
        pub index_owner: Option<String>,
        /// Epoch seconds until which `index_owner` holds the indexing lease.
        #[sea_orm(column_type = "Double")]
        pub index_lease_until: f64,
        pub created_at: DateTimeUtc,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}
