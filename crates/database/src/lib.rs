//! Relational metadata persistence (SeaORM/SQLite) for ingestion, search history, and deletion.

mod connection;
mod conversions;
pub mod entities;
pub mod migrator;
pub mod ops;
pub mod pipelines;
pub mod provenance_ids;
pub mod reembed_state;
pub mod session_qa;
pub mod sync;
mod traits;
mod types;
pub mod uuid_hex;

pub use connection::{close, connect, initialize, sqlite_url_is_in_memory};

/// Generic backend-label helper shared by the concrete public fn below and the
/// transaction-scoped internals in `ops::graph_storage` (a `DatabaseTransaction`
/// also implements `ConnectionTrait`). Kept crate-private so the published API
/// keeps its pre-0.1.4 `&DatabaseConnection` signature.
pub(crate) fn connection_system_label<C: sea_orm::ConnectionTrait>(db: &C) -> &'static str {
    use sea_orm::DatabaseBackend;
    match db.get_database_backend() {
        DatabaseBackend::Sqlite => "sqlite",
        DatabaseBackend::Postgres => "postgres",
        DatabaseBackend::MySql => "mysql",
        // `DatabaseBackend` is `#[non_exhaustive]` since SeaORM 2.0.
        _ => "unknown",
    }
}

/// Map the active SeaORM backend to a `cognee.db.system` string
/// matching the values used by the vector / graph adapters.
///
/// The tag values mirror Python's observability layer
/// (`cognee/modules/observability/tracing.py`) and the
/// `cognee.db.system` attribute exposed by every relational op span.
pub fn database_system_label(db: &DatabaseConnection) -> &'static str {
    connection_system_label(db)
}
/// The run-scoped sweep selector. Re-exported because it is the only argument
/// every run-scoped provenance query takes, and callers outside this crate
/// should not have to name `ops::graph_storage` to build one.
pub use ops::graph_storage::{ClaimantScope, RunScope};
pub use ops::session_lifecycle::DEFAULT_ABANDON_AFTER_SECONDS;
pub use pipelines::sea_orm_impl::{
    LIST_RUNS_CHUNKED_WINDOW, LIST_RUNS_MAX_BINDS, SeaOrmPipelineRunRepository,
};
pub use pipelines::{
    NoopPipelineRunRepository, PipelineRunEntry, PipelineRunListQuery, PipelineRunRepository,
    PipelineRunVisibility, PipelineRunWithAttributionRow, StampedRun,
};
pub use reembed_state::{
    DatasetReembedIncomplete, EMBEDDING_REEMBED_KEY, STAGED_COLLECTIONS_KEY, unfinished_reembed,
};
pub use sea_orm::DatabaseConnection;
pub use session_qa::{
    CaptureAdmission, CaptureDatasetSelector, CaptureEntryRow, CaptureIndexClaim,
    CaptureReceiptRow, CaptureScope, SessionQaPatch, SessionQaRow, SessionTraceRow,
};
pub use sync::{
    SeaOrmSyncOperationRepository, SyncOperationRepository, SyncOperationRow, SyncOperationStatus,
};
pub use traits::{
    AclDb, CostByModelRow, DatasetConfigDb, DatasetConfiguration, DatasetConfigurationPatch,
    DatasetDatabaseDb, DatasetDatabaseRecord, DatasetDb, DatasetStorageLifecycle, DeleteDb,
    IngestDb, ProvenanceDb, RelationalDb, SearchHistoryDb, SessionLifecycleDb, SessionListFilters,
    SessionListPage, SessionQaDb, SessionRowWithStatus, SessionStats, UsageKind,
};
pub use types::{
    DatabaseError, EdgeEvidence, EdgeEvidenceRecord, GraphEdge, GraphMetrics, GraphNode,
    PipelineRun, PipelineRunStatus, SearchHistoryEntry, SearchHistoryEntryType, TaskRun,
};

// The `auth`, `permissions`, `UserDb`/`RoleDb`/`TenantDb`,
// `SeaOrmUserAuthRepository`, `SeaOrmApiKeyRepository`, `ApiKey`, `AuthUser`,
// `CreateUserPayload`, `UpdateUserPayload`, `ActiveUserWithApiKeyCount` items
// are not part of this crate; a downstream ACL implementation owns them. The
// `types` module deliberately remains private — downstream callers reach
// `DatabaseError` via the top-level re-export above.
