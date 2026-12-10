//! One-call add + cognify + optional improve -- `remember()`.
//!
//! Composition of `add()` -> `cognify()` -> optionally `improve()`, with
//! session-mode support.
//!
//! Equivalent to Python's `cognee.api.v1.remember.remember()`.

use std::fmt;
use std::sync::Arc;
use std::time::Instant;

use cognee_cognify::cognify;
use cognee_cognify::{CognifyConfig, CognifyResult};
use cognee_core::DatasetLocks;
use cognee_database::{AclDb, PipelineRunRepository, RelationalDb, SessionLifecycleDb};
use cognee_embedding::EmbeddingEngine;
use cognee_graph::GraphDBTrait;
use cognee_ingestion::{AddParams, AddPipeline};
use cognee_llm::Llm;
use cognee_models::{DataInput, FeedbackEntry, MemoryEntry, QAEntry, TraceEntry};
use cognee_ontology::OntologyResolver;
use cognee_session::{SessionManager, SessionQAUpdate, SessionStore};
use cognee_storage::StorageTrait;
use cognee_vector::VectorDB;
use serde::{Deserialize, Serialize};
use tracing::{debug, info, warn};
use uuid::Uuid;

use super::auto_improve_debounce::session_improve_due;
use super::dataset_access::WriteAccess;
use super::error::ApiError;
use super::improve::{ImproveConfig, ImproveParams, ImproveResult, improve};

// ---------------------------------------------------------------------------
// Host admission for automatic improves
// ---------------------------------------------------------------------------

/// What the admission check is told about the automatic improve `remember()`
/// would run (Python passes the same as keyword arguments to its check,
/// `cognee/modules/improve/admission.py`).
#[derive(Debug, Clone)]
pub struct AutoImproveContext {
    /// The user the improve would run as.
    pub owner_id: Uuid,
    pub tenant_id: Option<Uuid>,
    pub dataset_name: String,
    /// Id of the dataset it would improve.
    pub dataset_id: Option<Uuid>,
    /// The session that was written, for the session bridge; `None` for the
    /// improve that follows a permanent remember.
    pub session_id: Option<String>,
    /// The session ids the improve would bridge into the graph (empty when
    /// none).
    pub session_ids: Vec<String>,
}

/// The check a host registers to veto an automatic improve before it starts:
/// `None` allows it, `Some(reason)` skips it with a short machine-readable
/// reason such as `"insufficient_credits"`.
pub type AutoImproveAdmission = Arc<
    dyn Fn(
            AutoImproveContext,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Option<String>> + Send>>
        + Send
        + Sync,
>;

static AUTO_IMPROVE_ADMISSION: std::sync::RwLock<Option<AutoImproveAdmission>> =
    std::sync::RwLock::new(None);

/// Register the check `remember()` consults before an automatic improve
/// (Python `register_auto_improve_admission`). One check per process: a later
/// registration replaces the earlier one. An explicit `improve()` call is never
/// gated.
pub fn register_auto_improve_admission(check: AutoImproveAdmission) {
    // lock poison is unrecoverable
    #[allow(clippy::expect_used, reason = "lock poison is unrecoverable")]
    let mut slot = AUTO_IMPROVE_ADMISSION
        .write()
        .expect("auto-improve admission lock poisoned");
    *slot = Some(check);
}

/// Remove the registered check; every automatic improve is allowed again.
pub fn clear_auto_improve_admission() {
    #[allow(clippy::expect_used, reason = "lock poison is unrecoverable")]
    let mut slot = AUTO_IMPROVE_ADMISSION
        .write()
        .expect("auto-improve admission lock poisoned");
    *slot = None;
}

/// Ask the registered check whether an automatic improve may start: its skip
/// reason, or `None` when the improve may run (nothing registered, the check
/// allowed it, or it answered with an empty reason, which Python treats as no
/// usable answer and allows).
pub async fn auto_improve_skip_reason(context: AutoImproveContext) -> Option<String> {
    #[allow(clippy::expect_used, reason = "lock poison is unrecoverable")]
    let check = AUTO_IMPROVE_ADMISSION
        .read()
        .expect("auto-improve admission lock poisoned")
        .clone()?;
    let reason = check(context).await?;
    if reason.trim().is_empty() {
        warn!(
            "improve: auto-improve admission check returned an empty reason, allowing the improve"
        );
        return None;
    }
    info!("remember: automatic improve skipped by the host admission check ({reason})");
    Some(reason)
}

/// Status of a remember operation.
///
/// **Decision 15** — library layer emits CamelCase `"PipelineRunStarted"`/
/// `"PipelineRunCompleted"`/`"PipelineRunErrored"`/`"SessionStored"` so the
/// in-process Rust SDK shares one status vocabulary with
/// `cognee_core::PipelineRunStatus`. The HTTP layer (E-01) translates this
/// to Python's lowercase wire format at the DTO boundary for strict Python
/// wire parity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RememberStatus {
    /// Pipeline has started but has not yet finished.
    ///
    /// Currently unused by the synchronous SDK [`remember`] (which always
    /// returns a terminal state). Exists for symmetry with
    /// [`cognee_core::pipeline::PipelineRunStatus`] and for future async /
    /// HTTP background-mode emission.
    #[serde(rename = "PipelineRunStarted")]
    Started,
    /// Pipeline finished successfully.
    #[serde(rename = "PipelineRunCompleted")]
    Completed,
    /// Pipeline finished with an error.
    #[serde(rename = "PipelineRunErrored")]
    Errored,
    /// Session-mode only: data was stored in the session cache.
    #[serde(rename = "SessionStored")]
    SessionStored,
}

impl From<cognee_core::pipeline::PipelineRunStatus> for RememberStatus {
    fn from(s: cognee_core::pipeline::PipelineRunStatus) -> Self {
        use cognee_core::pipeline::PipelineRunStatus;
        match s {
            PipelineRunStatus::Started => Self::Started,
            PipelineRunStatus::Completed => Self::Completed,
            PipelineRunStatus::Errored => Self::Errored,
        }
    }
}

/// Per-item information in the remember result.
///
/// Two shapes, as Python's `RememberResult.items` dicts: a stored data item
/// (`id`, `name`, `content_hash`, `token_count`, `data_size`, `mime_type`,
/// every key present), and a code repository of
/// `remember(content_type="code")` ([`Self::kind`] is
/// `"code_repository"`), which serializes only `kind`, `source`, `path`,
/// `id`, `pipeline_run_id`, `status` and `error`, each when set.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct RememberItemInfo {
    pub id: Option<Uuid>,
    pub name: Option<String>,
    pub content_hash: Option<String>,
    /// Token count (None when not yet computed).
    pub token_count: Option<i64>,
    /// Size of the raw data in bytes (None when unknown).
    pub data_size: Option<i64>,
    pub mime_type: Option<String>,
    /// `"code_repository"` for a repository of
    /// `remember(content_type="code")`; `None` for a data item.
    #[serde(default)]
    pub kind: Option<String>,
    /// Code repository: the spec as given, with any URL credentials removed.
    #[serde(default)]
    pub source: Option<String>,
    /// Code repository: the resolved local directory.
    #[serde(default)]
    pub path: Option<String>,
    /// Code repository: the `code_graph_pipeline` run that built it.
    #[serde(default)]
    pub pipeline_run_id: Option<Uuid>,
    /// Code repository: `"errored"` when it failed (unset otherwise).
    #[serde(default)]
    pub status: Option<String>,
    /// Code repository: why it failed.
    #[serde(default)]
    pub error: Option<String>,
}

/// The `kind` of a code repository item ([`RememberItemInfo::kind`]).
pub const CODE_REPOSITORY_ITEM_KIND: &str = "code_repository";

impl Serialize for RememberItemInfo {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut map = serializer.serialize_map(None)?;
        if let Some(kind) = &self.kind {
            // Python's code item dict, in its insertion order.
            map.serialize_entry("kind", kind)?;
            if let Some(source) = &self.source {
                map.serialize_entry("source", source)?;
            }
            if let Some(path) = &self.path {
                map.serialize_entry("path", path)?;
            }
            if let Some(id) = &self.id {
                map.serialize_entry("id", id)?;
            }
            if let Some(run_id) = &self.pipeline_run_id {
                map.serialize_entry("pipeline_run_id", run_id)?;
            }
            if let Some(status) = &self.status {
                map.serialize_entry("status", status)?;
            }
            if let Some(error) = &self.error {
                map.serialize_entry("error", error)?;
            }
        } else {
            map.serialize_entry("id", &self.id)?;
            map.serialize_entry("name", &self.name)?;
            map.serialize_entry("content_hash", &self.content_hash)?;
            map.serialize_entry("token_count", &self.token_count)?;
            map.serialize_entry("data_size", &self.data_size)?;
            map.serialize_entry("mime_type", &self.mime_type)?;
        }
        map.end()
    }
}

/// Result of a `remember()` call.
///
/// All fields are populated before the function returns — `remember()` is
/// strictly synchronous.
#[derive(Debug, Clone, Serialize)]
pub struct RememberResult {
    pub status: RememberStatus,
    pub dataset_name: String,
    pub dataset_id: Option<Uuid>,
    pub session_ids: Option<Vec<String>>,
    pub pipeline_run_id: Option<Uuid>,
    /// Wall-clock seconds the operation took. `None` when the operation has
    /// not produced a duration (Python parity:
    /// `RememberResult.elapsed_seconds: Optional[float]`).
    pub elapsed_seconds: Option<f64>,
    /// Content hash of the first item (Python parity for deduplication tracking).
    pub content_hash: Option<String>,
    pub items_processed: usize,
    pub items: Vec<RememberItemInfo>,
    pub error: Option<String>,
    /// Type discriminator for typed-entry remember (`"qa"` / `"trace"` /
    /// `"feedback"`). Populated by `remember_entry()` (LIB-01) in the
    /// typed-entry path; `None` for the file/text path.
    pub entry_type: Option<String>,
    /// Typed-entry id from `SessionManager`. Populated alongside
    /// [`Self::entry_type`].
    pub entry_id: Option<String>,
    #[serde(skip)]
    pub cognify_result: Option<CognifyResult>,
    /// The `ImproveResult` of the automatic `improve()` that followed the
    /// remember (`self_improvement=true`), one entry per stage with its status
    /// (Python `RememberResult.improve`). `None` when no improve ran: it was
    /// turned off, declined by the admission check (see
    /// [`Self::improve_skipped`]), it failed outright (see
    /// [`Self::improve_error`]), or (session mode) it runs detached in the
    /// background ([`Self::improve_launched`]). Serialized only when set.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub improve: Option<ImproveResult>,
    /// Why the automatic improve failed, when it did: the error `improve()`
    /// returned, or the errored stages of the result it returned. The remember
    /// itself succeeded in that case: [`Self::status`] is unchanged and
    /// [`Self::error`] stays `None`. Serialized only when set.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub improve_error: Option<String>,
    /// Why the step after the completed cognify run failed (Python
    /// `after_run_error`: the vector-store compaction or the document structure
    /// pass). Rust has no such step, so this is always `None`; the field keeps
    /// the result's shape equal to Python's. Serialized only when set.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub after_run_error: Option<String>,
    /// Why the automatic improve was not started, when the host's admission
    /// check declined it ([`register_auto_improve_admission`]): a short
    /// machine-readable reason such as `"insufficient_credits"`. The data was
    /// stored as usual and [`Self::improve`] stays `None`. Serialized only when
    /// set.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub improve_skipped: Option<String>,
    /// Session mode: the automatic improve was launched as a detached
    /// background task (Python's `RememberResult._task` being set). `false`
    /// when it is off, debounced, or the improve settings are invalid. Await
    /// it with [`crate::wait_for_background_tasks`].
    #[serde(skip)]
    pub improve_launched: bool,
}

impl RememberResult {
    /// Serialize to a plain JSON value (Python `to_dict()` parity).
    pub fn to_dict(&self) -> serde_json::Value {
        serde_json::to_value(self).unwrap_or(serde_json::Value::Null)
    }

    /// `true` if status is `Completed` or `SessionStored` (Python `__bool__`).
    pub fn is_success(&self) -> bool {
        matches!(
            self.status,
            RememberStatus::Completed | RememberStatus::SessionStored
        )
    }

    /// `true` always — every `RememberStatus` variant is terminal.
    ///
    /// `remember()` is synchronous; the result is always in a terminal state
    /// by the time the function returns.
    pub fn done(&self) -> bool {
        true
    }
}

impl fmt::Display for RememberResult {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "RememberResult(status={:?}, dataset={:?}",
            self.status, self.dataset_name
        )?;
        if let Some(ref ids) = self.session_ids {
            if ids.len() == 1 {
                write!(f, ", session_id={:?}", ids[0])?;
            } else {
                write!(f, ", session_ids={ids:?}")?;
            }
        }
        if let Some(id) = self.dataset_id {
            write!(f, ", dataset_id={id}")?;
        }
        if let Some(id) = self.pipeline_run_id {
            write!(f, ", pipeline_run_id={id}")?;
        }
        if self.items_processed > 0 {
            write!(f, ", items={}", self.items_processed)?;
        }
        if let Some(ref h) = self.content_hash {
            write!(f, ", content_hash={h:?}")?;
        }
        if let Some(elapsed) = self.elapsed_seconds {
            write!(f, ", elapsed={elapsed:.1}s")?;
        }
        if let Some(ref e) = self.error {
            write!(f, ", error={e:?}")?;
        }
        if let Some(ref improve) = self.improve {
            write!(f, ", improve={:?}", improve.status().as_str())?;
        }
        if let Some(ref e) = self.improve_error {
            write!(f, ", improve_error={e:?}")?;
        }
        if let Some(ref e) = self.after_run_error {
            write!(f, ", after_run_error={e:?}")?;
        }
        if let Some(ref e) = self.improve_skipped {
            write!(f, ", improve_skipped={e:?}")?;
        }
        write!(f, ")")
    }
}

/// The improve settings an automatic improve runs with, or `None` when it
/// does not run: Python's `self_improvement and auto_improve_enabled()`, on
/// both remember paths. `improve.auto_enabled = false` is the kill switch an
/// explicit `self_improvement = true` does not override; invalid settings
/// (`None`) skip the improve, never the ingestion.
fn auto_improve_config(
    self_improvement: bool,
    improve_config: Option<ImproveConfig>,
) -> Option<ImproveConfig> {
    improve_config.filter(|config| self_improvement && config.auto_enabled)
}

// ---------------------------------------------------------------------------
// Public entry point
// ---------------------------------------------------------------------------

/// One-call add + cognify + optional improve.
///
/// **Permanent Memory Mode** (no `session_id`):
/// 1. `add()` to ingest data.
/// 2. `cognify()` to extract knowledge graph.
/// 3. If `self_improvement=true` and `improve_config.auto_enabled`, `improve()`
///    on the dataset (as Python's `remember(self_improvement=True)` does;
///    memify is not involved). `IMPROVE_AUTO_ENABLED=false` is the kill switch
///    on both paths, as in Python (`remember.py`:
///    `self_improvement and auto_improve_enabled()`). A host admission check
///    ([`register_auto_improve_admission`]) may decline it first; its reason
///    is reported as `improve_skipped`.
///
/// **Session Memory Mode** (with `session_id`):
/// 1. Convert data inputs to text.
/// 2. Store in session cache as Q&A entry.
/// 3. If `self_improvement=true` and `improve_config` allows it
///    (`auto_enabled`, then the host admission check, then the debounce of
///    `debounce_entries` / `debounce_seconds`), launch `improve(session_ids=[session_id])` as a
///    **detached** background task in the process-wide
///    [`BackgroundTasks`](crate::BackgroundTasks) registry, as Python does.
///    Its failures are logged, never returned. A short-lived host drains the
///    registry ([`crate::wait_for_background_tasks`]) before exiting.
///
/// `improve_config` is the validated improve settings
/// ([`Settings::auto_improve_config`](crate::config::Settings::auto_improve_config));
/// `None` (invalid settings) skips the automatic improve — an improve-only
/// knob never blocks ingestion. `personalization` and `auto_feedback` are
/// handed to that improve (see [`ImproveParams`]).
///
/// The permanent mode is synchronous and returns a fully-populated
/// [`RememberResult`]; background dispatch of it is a host-side concern
/// (e.g. the HTTP server via `PipelineRunRegistry::register_background`).
///
/// [`remember_with_params`] takes the add options (`branch`, …) as well.
#[allow(clippy::too_many_arguments)]
pub async fn remember(
    data: Vec<DataInput>,
    dataset_name: &str,
    session_id: Option<&str>,
    self_improvement: bool,
    owner_id: Uuid,
    tenant_id: Option<Uuid>,
    add_pipeline: Arc<AddPipeline>,
    llm: Arc<dyn Llm>,
    storage: Arc<dyn StorageTrait>,
    graph_db: Arc<dyn GraphDBTrait>,
    vector_db: Arc<dyn VectorDB>,
    embedding_engine: Arc<dyn EmbeddingEngine>,
    db: Option<Arc<dyn RelationalDb>>,
    session_store: Option<Arc<dyn SessionStore>>,
    session_manager: Option<Arc<SessionManager>>,
    ontology_resolver: Arc<dyn OntologyResolver>,
    cognify_config: Arc<CognifyConfig>,
    improve_config: Option<ImproveConfig>,
    personalization: cognee_search::PreferenceConfig,
    auto_feedback: bool,
) -> Result<RememberResult, ApiError> {
    remember_with_params(
        data,
        dataset_name,
        session_id,
        self_improvement,
        owner_id,
        tenant_id,
        add_pipeline,
        llm,
        storage,
        graph_db,
        vector_db,
        embedding_engine,
        db,
        session_store,
        session_manager,
        ontology_resolver,
        cognify_config,
        improve_config,
        personalization,
        auto_feedback,
        &AddParams::default(),
    )
    .await
}

/// [`remember`] with the options of its `add()` step (Python's `remember()`
/// forwards its `**kwargs`, e.g. `branch`, to `add()`). They apply to the
/// permanent mode only: a session-scoped remember never adds, so a `branch`
/// with `session_id` is refused (Python: "branch is not supported when
/// session_id is provided.").
///
/// # Errors
///
/// [`ApiError::InvalidArgument`] for a `branch` with `session_id`; otherwise
/// as [`remember`].
#[allow(clippy::too_many_arguments)]
pub async fn remember_with_params(
    data: Vec<DataInput>,
    dataset_name: &str,
    session_id: Option<&str>,
    self_improvement: bool,
    owner_id: Uuid,
    tenant_id: Option<Uuid>,
    add_pipeline: Arc<AddPipeline>,
    llm: Arc<dyn Llm>,
    storage: Arc<dyn StorageTrait>,
    graph_db: Arc<dyn GraphDBTrait>,
    vector_db: Arc<dyn VectorDB>,
    embedding_engine: Arc<dyn EmbeddingEngine>,
    db: Option<Arc<dyn RelationalDb>>,
    session_store: Option<Arc<dyn SessionStore>>,
    session_manager: Option<Arc<SessionManager>>,
    ontology_resolver: Arc<dyn OntologyResolver>,
    cognify_config: Arc<CognifyConfig>,
    improve_config: Option<ImproveConfig>,
    personalization: cognee_search::PreferenceConfig,
    auto_feedback: bool,
    add_params: &AddParams,
) -> Result<RememberResult, ApiError> {
    let start = Instant::now();
    if session_id.is_some() && add_params.branch.is_some() {
        return Err(ApiError::InvalidArgument(
            "branch is not supported when session_id is provided.".to_string(),
        ));
    }

    // Mirrors Python `send_telemetry("cognee.remember", ...)` from
    // cognee/api/v1/remember/remember.py:624.
    #[cfg(feature = "telemetry")]
    {
        let data_size_bytes: usize = data
            .iter()
            .map(|d| match d {
                DataInput::Text(s) => s.len(),
                _ => 0,
            })
            .sum();
        let item_count = data.len();
        let mode = if session_id.is_some() {
            "session"
        } else {
            "permanent"
        };
        cognee_telemetry::send_telemetry(
            "cognee.remember",
            owner_id,
            Some(serde_json::json!({
                "mode": mode,
                "data_size_bytes": data_size_bytes,
                "item_count": item_count,
                "session_id": session_id,
            })),
        );
    }

    // -- Session Memory Mode --
    if let Some(sid) = session_id {
        return remember_session(
            &data,
            dataset_name,
            sid,
            self_improvement,
            owner_id,
            tenant_id,
            add_pipeline,
            llm,
            storage,
            graph_db,
            vector_db,
            embedding_engine,
            db,
            session_store,
            session_manager,
            ontology_resolver,
            cognify_config,
            improve_config,
            personalization,
            auto_feedback,
            start,
        )
        .await;
    }

    // -- Permanent Memory Mode --
    // The same kill switch as the session path: an explicit
    // `self_improvement = true` does not override `auto_enabled = false`, and
    // invalid improve settings skip the self-improvement, never the ingestion.
    let improve_config = auto_improve_config(self_improvement, improve_config);
    remember_permanent_blocking(
        data,
        dataset_name,
        improve_config,
        personalization,
        auto_feedback,
        owner_id,
        tenant_id,
        &add_pipeline,
        llm,
        storage,
        graph_db,
        vector_db,
        embedding_engine,
        db,
        session_store,
        session_manager,
        ontology_resolver,
        &cognify_config,
        add_params,
        start,
    )
    .await
}

// ---------------------------------------------------------------------------
// Permanent mode: blocking
// ---------------------------------------------------------------------------

/// Outcome of the permanent-mode pipeline.
struct PermanentOutcome {
    dataset_id: Uuid,
    pipeline_run_id: Uuid,
    items: Vec<RememberItemInfo>,
    items_processed: usize,
    content_hash: Option<String>,
    cognify_result: CognifyResult,
    improve: Option<ImproveResult>,
    improve_error: Option<String>,
    improve_skipped: Option<String>,
}

#[allow(clippy::too_many_arguments)]
async fn run_permanent_inner(
    data: Vec<DataInput>,
    dataset_name: &str,
    improve_config: Option<ImproveConfig>,
    personalization: cognee_search::PreferenceConfig,
    auto_feedback: bool,
    owner_id: Uuid,
    tenant_id: Option<Uuid>,
    add_pipeline: &AddPipeline,
    llm: Arc<dyn Llm>,
    storage: Arc<dyn StorageTrait>,
    graph_db: Arc<dyn GraphDBTrait>,
    vector_db: Arc<dyn VectorDB>,
    embedding_engine: Arc<dyn EmbeddingEngine>,
    db: Option<Arc<dyn RelationalDb>>,
    session_store: Option<Arc<dyn SessionStore>>,
    session_manager: Option<Arc<SessionManager>>,
    ontology_resolver: Arc<dyn OntologyResolver>,
    cognify_config: &CognifyConfig,
    add_params: &AddParams,
) -> Result<PermanentOutcome, ApiError> {
    // Host admission, asked before any work starts and only when an improve
    // would otherwise run (Python `remember.py:2033-2047`). The data is stored
    // either way.
    let mut improve_config = improve_config;
    let mut improve_skipped = None;
    if improve_config.is_some() {
        improve_skipped = auto_improve_skip_reason(AutoImproveContext {
            owner_id,
            tenant_id,
            dataset_name: dataset_name.to_string(),
            dataset_id: Some(cognee_ingestion::generate_dataset_id(
                dataset_name,
                owner_id,
                tenant_id,
            )),
            session_id: None,
            session_ids: Vec::new(),
        })
        .await;
        if improve_skipped.is_some() {
            improve_config = None;
        }
    }

    let data_items = add_pipeline
        .add_with_params(data, dataset_name, owner_id, tenant_id, add_params)
        .await
        .map_err(|e| ApiError::Ingestion(e.to_string()))?;

    let items: Vec<RememberItemInfo> = data_items
        .iter()
        .map(|d| RememberItemInfo {
            id: Some(d.id),
            name: Some(d.name.clone()),
            content_hash: Some(d.content_hash.clone()),
            token_count: (d.token_count >= 0).then_some(d.token_count),
            data_size: (d.data_size >= 0).then_some(d.data_size),
            mime_type: Some(d.mime_type.clone()),
            ..RememberItemInfo::default()
        })
        .collect();

    let content_hash_first = items.first().and_then(|i| i.content_hash.clone());
    let items_processed = items.len();

    let dataset_id = cognee_ingestion::generate_dataset_id(dataset_name, owner_id, tenant_id);
    // The Rust cognify pipeline does not expose a pipeline run ID today;
    // synthesize one per-call to preserve Python API parity.
    let pipeline_run_id = Uuid::new_v4();

    // OSS build has no DB-backed user lookup (there is no `users` table in
    // the OSS schema), so we always fall back to `None`. `cognify()`
    // then uses `user_id.to_string()` as the provenance stamp, matching
    // Python's unauthenticated-run behaviour.
    let user_email: Option<String> = None;

    // LIB-06-03: `cognify()` now requires `Arc<dyn RelationalDb>` and an
    // `Arc<dyn CpuPool>` (Decision 1).
    let database = db
        .clone()
        .ok_or_else(|| ApiError::Cognify("cognify requires a relational database".to_string()))?;
    let thread_pool: Arc<dyn cognee_core::CpuPool> = Arc::new(
        cognee_core::RayonThreadPool::with_default_threads()
            .map_err(|e| ApiError::Cognify(format!("failed to construct thread pool: {e}")))?,
    );

    // Cognify.
    // Gap 08-07: persist the `pipeline_runs` trail through the
    // real SeaORM repo when a database is available; embedded callers fall
    // back to the no-op repo.
    let pipeline_run_repo: Arc<dyn PipelineRunRepository> = Arc::clone(&database).pipeline_runs();
    // Boxed, as is the improve below: their futures are large, and inline
    // they would make `remember()`'s own future overflow a 2 MiB thread
    // stack in debug builds.
    let cognify_result = Box::pin(cognify(
        data_items,
        dataset_id,
        Some(owner_id),
        user_email,
        tenant_id,
        Arc::clone(&llm),
        Arc::clone(&storage),
        Arc::clone(&graph_db),
        Arc::clone(&vector_db),
        Arc::clone(&embedding_engine),
        database,
        Arc::clone(&pipeline_run_repo),
        thread_pool,
        Arc::clone(&ontology_resolver),
        cognify_config,
    ))
    .await
    .map_err(|e| ApiError::Cognify(e.to_string()))?;

    // Optional self-improvement via improve() on the dataset, as Python's
    // `remember(self_improvement=True)` does. Failures are non-fatal: the
    // data is already stored, so the error is reported on the result.
    let mut improve_result = None;
    let mut improve_error = None;
    if let Some(config) = improve_config {
        match Box::pin(improve(ImproveParams {
            dataset_name: dataset_name.to_string(),
            dataset_id: None,
            session_ids: None,
            owner_id,
            tenant_id,
            feedback_alpha: None,
            config,
            personalization,
            auto_feedback,
            llm,
            storage,
            graph_db,
            vector_db,
            embedding_engine,
            ontology_resolver,
            db,
            session_store,
            session_manager,
            add_pipeline: Some(add_pipeline),
            dataset_locks: None,
            cognify_config,
            build_global_context_index: None,
            review_conflicts: None,
            build_truth_subspace: false,
            run_in_background: false,
        }))
        .await
        {
            Ok(r) => {
                improve_error = r.error_text();
                if let Some(error) = &improve_error {
                    warn!("remember: self-improvement reported errors (non-fatal): {error}");
                }
                improve_result = Some(r);
            }
            Err(e) => {
                let msg = e.to_string();
                warn!("remember: improve failed (non-fatal): {msg}");
                improve_error = Some(msg);
            }
        }
    }

    Ok(PermanentOutcome {
        dataset_id,
        pipeline_run_id,
        items,
        items_processed,
        content_hash: content_hash_first,
        cognify_result,
        improve: improve_result,
        improve_error,
        improve_skipped,
    })
}

#[allow(clippy::too_many_arguments)]
async fn remember_permanent_blocking(
    data: Vec<DataInput>,
    dataset_name: &str,
    improve_config: Option<ImproveConfig>,
    personalization: cognee_search::PreferenceConfig,
    auto_feedback: bool,
    owner_id: Uuid,
    tenant_id: Option<Uuid>,
    add_pipeline: &AddPipeline,
    llm: Arc<dyn Llm>,
    storage: Arc<dyn StorageTrait>,
    graph_db: Arc<dyn GraphDBTrait>,
    vector_db: Arc<dyn VectorDB>,
    embedding_engine: Arc<dyn EmbeddingEngine>,
    db: Option<Arc<dyn RelationalDb>>,
    session_store: Option<Arc<dyn SessionStore>>,
    session_manager: Option<Arc<SessionManager>>,
    ontology_resolver: Arc<dyn OntologyResolver>,
    cognify_config: &CognifyConfig,
    add_params: &AddParams,
    start: Instant,
) -> Result<RememberResult, ApiError> {
    let outcome = run_permanent_inner(
        data,
        dataset_name,
        improve_config,
        personalization,
        auto_feedback,
        owner_id,
        tenant_id,
        add_pipeline,
        llm,
        storage,
        graph_db,
        vector_db,
        embedding_engine,
        db,
        session_store,
        session_manager,
        ontology_resolver,
        cognify_config,
        add_params,
    )
    .await?;

    let elapsed = start.elapsed().as_secs_f64();

    Ok(RememberResult {
        status: RememberStatus::Completed,
        dataset_name: dataset_name.to_string(),
        dataset_id: Some(outcome.dataset_id),
        session_ids: None,
        pipeline_run_id: Some(outcome.pipeline_run_id),
        elapsed_seconds: Some(elapsed),
        content_hash: outcome.content_hash,
        items_processed: outcome.items_processed,
        items: outcome.items,
        error: None,
        entry_type: None,
        entry_id: None,
        cognify_result: Some(outcome.cognify_result),
        improve: outcome.improve,
        improve_error: outcome.improve_error,
        after_run_error: None,
        improve_skipped: outcome.improve_skipped,
        improve_launched: false,
    })
}

// ---------------------------------------------------------------------------
// Session mode
// ---------------------------------------------------------------------------

/// Session-mode remember: store data as Q&A text in the session cache, then
/// launch the automatic improve when it is due (see [`remember`]).
#[allow(clippy::too_many_arguments)]
async fn remember_session(
    data: &[DataInput],
    dataset_name: &str,
    session_id: &str,
    self_improvement: bool,
    owner_id: Uuid,
    tenant_id: Option<Uuid>,
    add_pipeline: Arc<AddPipeline>,
    llm: Arc<dyn Llm>,
    storage: Arc<dyn StorageTrait>,
    graph_db: Arc<dyn GraphDBTrait>,
    vector_db: Arc<dyn VectorDB>,
    embedding_engine: Arc<dyn EmbeddingEngine>,
    db: Option<Arc<dyn RelationalDb>>,
    session_store: Option<Arc<dyn SessionStore>>,
    session_manager: Option<Arc<SessionManager>>,
    ontology_resolver: Arc<dyn OntologyResolver>,
    cognify_config: Arc<CognifyConfig>,
    improve_config: Option<ImproveConfig>,
    personalization: cognee_search::PreferenceConfig,
    auto_feedback: bool,
    start: Instant,
) -> Result<RememberResult, ApiError> {
    let store = session_store.clone().ok_or_else(|| {
        ApiError::InvalidArgument(
            "session_id provided but no session_store is available".to_string(),
        )
    })?;

    // Convert data inputs to text representation.
    let texts: Vec<String> = data
        .iter()
        .map(|di| match di {
            DataInput::Text(t) => t.clone(),
            DataInput::FilePath(p) => format!("[file: {p}]"),
            other => format!("{other:?}"),
        })
        .collect();

    let combined_text = texts.join("\n\n");
    let user_id_str = owner_id.to_string();

    // Store as a Q&A entry (question="" since this is ingestion, not a query).
    // With session memory switched off this is not an error: Python's
    // `_add_to_session` logs and returns, and remember still reports the
    // session and runs the improve bridge.
    match store
        .create_qa_entry(session_id, Some(&user_id_str), "", &combined_text, None)
        .await
    {
        Ok(_) => info!(
            session_id = session_id,
            text_len = combined_text.len(),
            "remember: stored data in session cache"
        ),
        Err(cognee_session::SessionError::Disabled) => {
            warn!("remember: session cache not available (enable CACHING=true)");
        }
        Err(e) => return Err(e.into()),
    }

    // Gate, host admission (asked inside, so every launcher is gated),
    // debounce, then the detached improve.
    let launch = launch_session_auto_improve(SessionAutoImprove {
        dataset_name: dataset_name.to_string(),
        dataset_id: None,
        session_id: session_id.to_string(),
        owner_id,
        tenant_id,
        self_improvement,
        improve_config,
        personalization,
        auto_feedback,
        llm,
        storage,
        graph_db,
        vector_db,
        embedding_engine,
        ontology_resolver,
        db,
        session_store,
        session_manager,
        add_pipeline,
        cognify_config,
    })
    .await;

    let elapsed = start.elapsed().as_secs_f64();

    Ok(RememberResult {
        status: RememberStatus::SessionStored,
        dataset_name: dataset_name.to_string(),
        dataset_id: None,
        session_ids: Some(vec![session_id.to_string()]),
        pipeline_run_id: None,
        elapsed_seconds: Some(elapsed),
        content_hash: None,
        items_processed: data.len(),
        items: vec![],
        error: None,
        entry_type: None,
        entry_id: None,
        cognify_result: None,
        improve: None,
        improve_error: None,
        after_run_error: None,
        improve_skipped: launch.skipped,
        improve_launched: launch.launched,
    })
}

// ---------------------------------------------------------------------------
// Typed-entry dispatch (`remember_entry`) — LIB-01 / Decision 2 / Decision 5
// ---------------------------------------------------------------------------

/// The inputs of a session `remember()`'s automatic improve
/// ([`launch_session_auto_improve`]): the run's identity, its gate and the
/// handles the detached improve owns.
pub struct SessionAutoImprove {
    /// Dataset the session is bridged into.
    pub dataset_name: String,
    /// The dataset's id when the host already resolved it; `None` resolves
    /// `dataset_name` among the owner's datasets.
    pub dataset_id: Option<Uuid>,
    /// The session to bridge.
    pub session_id: String,
    /// Owner of the session and the dataset.
    pub owner_id: Uuid,
    /// Tenant of the dataset.
    pub tenant_id: Option<Uuid>,
    /// The caller's `self_improvement` flag.
    pub self_improvement: bool,
    /// The validated improve settings; `None` (invalid settings) skips.
    pub improve_config: Option<ImproveConfig>,
    /// The personalization settings handed to the improve
    /// ([`ImproveParams::personalization`]).
    pub personalization: cognee_search::PreferenceConfig,
    /// Handed to the improve ([`ImproveParams::auto_feedback`]).
    pub auto_feedback: bool,
    /// LLM handle.
    pub llm: Arc<dyn Llm>,
    /// File storage handle.
    pub storage: Arc<dyn StorageTrait>,
    /// Graph database handle.
    pub graph_db: Arc<dyn GraphDBTrait>,
    /// Vector database handle.
    pub vector_db: Arc<dyn VectorDB>,
    /// Embedding engine handle.
    pub embedding_engine: Arc<dyn EmbeddingEngine>,
    /// Ontology resolver handle.
    pub ontology_resolver: Arc<dyn OntologyResolver>,
    /// Metadata DB connection.
    pub db: Option<Arc<dyn RelationalDb>>,
    /// Session backing store.
    pub session_store: Option<Arc<dyn SessionStore>>,
    /// Session manager (also the debounce state).
    pub session_manager: Option<Arc<SessionManager>>,
    /// Add pipeline of the cognify-backed stages (and its dataset locks).
    pub add_pipeline: Arc<AddPipeline>,
    /// Cognify configuration of the cognify-backed stages.
    pub cognify_config: Arc<CognifyConfig>,
}

/// What [`launch_session_auto_improve`] did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionAutoImproveLaunch {
    /// The improve was launched as a detached background task.
    pub launched: bool,
    /// The host admission check's reason for declining the improve
    /// ([`register_auto_improve_admission`]); `launched` is then `false`. The
    /// caller reports it as `RememberResult.improve_skipped`.
    pub skipped: Option<String>,
}

/// The automatic improve of a session `remember()` — Python's session
/// branch: gate (`self_improvement` and `improve.auto_enabled`), the host
/// admission check (`remember.py:2025-2047`, asked before the debounce so a
/// declined improve does not spend the debounce window), debounce, then
/// `improve(session_ids=[session])` as a **detached** task in the
/// process-wide background registry ([`crate::wait_for_background_tasks`]
/// drains it). Its failures are logged, never returned.
///
/// [`remember`] calls this after storing the entry; a host that stores the
/// session entry itself (the HTTP server) calls it the same way and gets the
/// same admission check.
pub async fn launch_session_auto_improve(request: SessionAutoImprove) -> SessionAutoImproveLaunch {
    let SessionAutoImprove {
        dataset_name,
        dataset_id,
        session_id,
        owner_id,
        tenant_id,
        self_improvement,
        improve_config,
        personalization,
        auto_feedback,
        llm,
        storage,
        graph_db,
        vector_db,
        embedding_engine,
        ontology_resolver,
        db,
        session_store,
        session_manager,
        add_pipeline,
        cognify_config,
    } = request;

    let Some(config) = auto_improve_config(self_improvement, improve_config) else {
        if self_improvement {
            debug!("remember: automatic improve disabled or unavailable");
        }
        return SessionAutoImproveLaunch::default();
    };
    // Host admission, asked only when the improve would otherwise run: the
    // entry stays stored, the improve is skipped with the host's reason.
    let skipped = auto_improve_skip_reason(AutoImproveContext {
        owner_id,
        tenant_id,
        dataset_name: dataset_name.clone(),
        dataset_id: Some(dataset_id.unwrap_or_else(|| {
            cognee_ingestion::generate_dataset_id(&dataset_name, owner_id, tenant_id)
        })),
        session_id: Some(session_id.clone()),
        session_ids: vec![session_id.clone()],
    })
    .await;
    if skipped.is_some() {
        return SessionAutoImproveLaunch {
            launched: false,
            skipped,
        };
    }
    // Debounce: bridge only after enough new entries or enough time since the
    // last automatic improve of this session. The default thresholds fire
    // every time and read nothing.
    let user_id = owner_id.to_string();
    if !session_improve_due(session_manager.as_deref(), &config, &user_id, &session_id).await {
        return SessionAutoImproveLaunch::default();
    }

    // Detached, as Python's `asyncio.create_task(_session_improve())`: the
    // session write already succeeded, so a failed bridge is only logged.
    crate::background_tasks::spawn_background_task(async move {
        let result = improve(ImproveParams {
            dataset_name,
            dataset_id,
            session_ids: Some(vec![session_id.clone()]),
            owner_id,
            tenant_id,
            feedback_alpha: None,
            config,
            personalization,
            auto_feedback,
            llm,
            storage,
            graph_db,
            vector_db,
            embedding_engine,
            ontology_resolver,
            db,
            session_store,
            session_manager,
            add_pipeline: Some(add_pipeline.as_ref()),
            // The add pipeline's registry, else the process-wide one.
            dataset_locks: None,
            cognify_config: &cognify_config,
            build_global_context_index: None,
            review_conflicts: None,
            build_truth_subspace: false,
            run_in_background: false,
        })
        .await;
        match result {
            Ok(result) if result.status() == super::improve::ImproveStatus::Errored => {
                warn!(
                    session_id,
                    stages = %result.stage_summary(),
                    "remember: session improve reported errors (non-fatal)"
                );
            }
            Ok(result) => info!(
                session_id,
                status = result.status().as_str(),
                stages = %result.stage_summary(),
                "remember: session bridged to permanent graph"
            ),
            // A fatal-stage abort (`ApiError::ImproveAborted`) included.
            Err(e) => warn!(
                session_id,
                "remember: session improve failed (non-fatal): {e}"
            ),
        }
    });
    SessionAutoImproveLaunch {
        launched: true,
        skipped: None,
    }
}

/// Dispatch a typed [`MemoryEntry`] to the appropriate `SessionManager`
/// method.
///
/// Mirrors Python's `_dispatch_session_entry` at
/// `cognee/api/v1/remember/remember.py:610-799`. The `entry_type` /
/// `entry_id` fields on the returned [`RememberResult`] are populated for
/// **all three** branches; the HTTP DTO (E-02) carries them through to the
/// wire.
///
/// **Behavior**:
/// - Empty `session_id` returns `Err(ApiError::InvalidArgument)` (Python
///   parity: `ValueError` → HTTP 400 at the handler boundary).
/// - Session memory switched off (`session.caching`, Python's
///   `CACHING=false`) returns `Err(ApiError::Session(SessionError::Disabled))`
///   before any other work, for every entry type (Python parity: the
///   "Session cache unavailable" `RuntimeError`).
/// - **Dataset binding** (with a relational `db`): the entry's dataset is
///   resolved before anything is cached, as Python's `_resolve_entry_dataset`
///   does (`remember.py:539-584`). A session is bound to one dataset by its
///   first write: a bound session targets its binding, an unbound one
///   `dataset_id` or else `dataset_name` (created for the caller when it
///   does not exist). The caller must be allowed to write the dataset
///   (`ApiError::PermissionDenied`; an unknown id answers the same). On a
///   bound session a `dataset_id` that disagrees with the binding is
///   `ApiError::InvalidArgument`, and so is a `dataset_name` other than the
///   binding's when no `dataset_id` is given, except the
///   [`DEFAULT_DATASET_NAME`](crate::config::DEFAULT_DATASET_NAME), which
///   cannot be told apart from no name. The session is then bound through
///   [`SessionLifecycleDb::ensure_and_touch_session`] and, when it was
///   unbound, re-read: a concurrent writer that bound it to another dataset
///   first (or a session that is no longer running, so the upsert left it
///   unbound) is `ApiError::InvalidArgument` (Python's
///   `_bind_session_dataset`, `remember.py:587-607`). The result carries the
///   resolved `dataset_id` and `dataset_name`. Without a `db` nothing is
///   resolved or bound and `dataset_id` stays `None`.
/// - `MemoryEntry::Qa` → [`SessionManager::save_qa`]; if any of
///   `feedback_text` / `feedback_score` / `used_graph_element_ids` is set,
///   a follow-up [`SessionManager::update_qa`] applies the partial update.
///   `entry_type = "qa"`, `entry_id = qa_id`.
/// - `MemoryEntry::Trace` → [`SessionManager::add_agent_trace_step`].
///   `method_params.unwrap_or(Value::Null)` is passed because the Rust
///   signature requires a non-`Option` value. Feedback generation happens
///   inside `SessionManager` based on `generate_feedback_with_llm` and
///   whether an LLM is wired. `entry_type = "trace"`, `entry_id = trace_id`.
/// - `MemoryEntry::Feedback` → [`SessionManager::add_feedback`]. On
///   `Ok(true)` the result reports `RememberStatus::SessionStored` with
///   `entry_id = qa_id`. On `Ok(false)` the result reports
///   `RememberStatus::Errored` with `error = Some("add_feedback: QA <id>
///   not found in session <sid>")`. `entry_type = "feedback"`.
///
/// **LLM feedback**: When `TraceEntry::generate_feedback_with_llm` is `true`,
/// automatic feedback analysis is on (the manager's `auto_feedback`, Python's
/// `AUTO_FEEDBACK`; see [`SessionManager::auto_feedback_enabled`]) and `llm`
/// is `Some`, the trace entry's `session_feedback` is produced by calling the
/// LLM with the `agent_trace_feedback_summary_system` prompt (Python parity);
/// the call is bounded by the manager's feedback timeout
/// (`session.feedback_llm_timeout_ms`, default 8 s). On timeout, LLM error,
/// missing `llm` handle, or empty `method_return_value`, the implementation
/// falls back to the deterministic Python-parity strings
/// (`"<origin> succeeded."` / `"<origin> failed. Reason: ..."` /
/// `"<origin> failed."`). When `generate_feedback_with_llm` is `false` or
/// `auto_feedback` is off, the deterministic fallback is recorded regardless
/// — also Python parity (`session_manager.py:241`).
///
/// **Agent context**: while `auto_feedback` is on, a stored trace entry also
/// runs the agent-context extraction (Python's
/// `_maybe_extract_agent_context`): an `error` step with an `error_message`
/// becomes an `agent`-profile `failure_lessons` session-context entry, and
/// every `TRACE_EXTRACTION_INTERVAL` new steps an LLM batch pass distils
/// lessons from them. It fails open: an extraction error is logged and the
/// entry is still stored.
#[allow(clippy::too_many_arguments)]
pub async fn remember_entry(
    entry: MemoryEntry,
    dataset_name: &str,
    dataset_id: Option<Uuid>,
    session_id: &str,
    owner_id: Uuid,
    tenant_id: Option<Uuid>,
    db: Option<Arc<dyn RelationalDb>>,
    acl_db: Option<Arc<dyn AclDb>>,
    dataset_locks: Option<Arc<DatasetLocks>>,
    session_store: Option<Arc<dyn SessionStore>>,
    session_manager: Option<Arc<SessionManager>>,
    llm: Option<Arc<dyn Llm>>,
) -> Result<RememberResult, ApiError> {
    remember_entry_with_parent(
        entry,
        dataset_name,
        dataset_id,
        session_id,
        owner_id,
        tenant_id,
        None,
        db,
        acl_db,
        dataset_locks,
        session_store,
        session_manager,
        llm,
    )
    .await
}

/// [`remember_entry`] for an agent/service caller: a dataset the entry
/// creates by name is granted (with an `acl_db`) to `parent_user_id` too,
/// beside the owner, as Python's `create_authorized_dataset` grants
/// `user.parent_user_id`. An existing dataset is left untouched, and a parent
/// equal to the owner grants nothing more. OSS has no user store, so the id
/// is granted as given: pass an already-resolved parent.
#[allow(clippy::too_many_arguments)]
pub async fn remember_entry_with_parent(
    entry: MemoryEntry,
    dataset_name: &str,
    dataset_id: Option<Uuid>,
    session_id: &str,
    owner_id: Uuid,
    tenant_id: Option<Uuid>,
    parent_user_id: Option<Uuid>,
    db: Option<Arc<dyn RelationalDb>>,
    acl_db: Option<Arc<dyn AclDb>>,
    dataset_locks: Option<Arc<DatasetLocks>>,
    _session_store: Option<Arc<dyn SessionStore>>,
    session_manager: Option<Arc<SessionManager>>,
    llm: Option<Arc<dyn Llm>>,
) -> Result<RememberResult, ApiError> {
    let start = Instant::now();

    if session_id.is_empty() {
        return Err(ApiError::InvalidArgument(
            "session_id is required for typed memory entries".to_string(),
        ));
    }

    let base_session_manager = session_manager.ok_or_else(|| {
        ApiError::InvalidArgument("SessionManager is required for typed memory entries".to_string())
    })?;
    // Python's `_dispatch_session_entry` raises "Session cache unavailable"
    // before anything else: no session_records upsert, no feedback LLM call.
    if !base_session_manager.is_available() {
        return Err(cognee_session::SessionError::Disabled.into());
    }
    let sm = if let Some(llm) = llm.clone() {
        Arc::new(base_session_manager.as_ref().clone().with_llm(llm))
    } else {
        base_session_manager
    };

    // Resolve write access and bind the session before caching any content
    // (Python's `_dispatch_session_entry`, `remember.py:711-722`). Unlike the
    // old best-effort pre-upsert, a failure here fails the entry, as it
    // does in Python.
    let dataset = match db.as_deref() {
        Some(database) => {
            let locks = dataset_locks.unwrap_or_else(DatasetLocks::global);
            let access = WriteAccess {
                db: database,
                acl: acl_db.as_deref(),
                locks: &locks,
                owner_id,
                tenant_id,
                parent_user_id,
                internal: ApiError::Ingestion,
            };
            let (dataset, was_bound) =
                resolve_entry_dataset(&access, session_id, dataset_name, dataset_id).await?;
            bind_session_dataset(database, session_id, owner_id, dataset.id, was_bound).await?;
            Some(dataset)
        }
        None => None,
    };

    let user_id_str = owner_id.to_string();
    let entry_type_str = entry.type_str();

    let mut status = RememberStatus::SessionStored;
    let mut error: Option<String> = None;

    let entry_id: Option<String> = match entry {
        MemoryEntry::Qa(q) => {
            let QAEntry {
                question,
                answer,
                context,
                feedback_text,
                feedback_score,
                used_graph_element_ids,
            } = q;

            let qa_id = sm
                .save_qa(
                    Some(session_id),
                    Some(&user_id_str),
                    &question,
                    &answer,
                    Some(context.as_str()),
                    // used_graph_element_ids handled by the follow-up update below
                    // when the raw JSON value needs schema-validation first.
                    None,
                    None,
                )
                .await?;

            // Follow-up partial update when any of the optional fields are
            // present. Composes existing methods rather than widening
            // `save_qa`'s public signature (see task §3 rationale).
            if feedback_text.is_some()
                || feedback_score.is_some()
                || used_graph_element_ids.is_some()
            {
                let used_graph_element_ids_typed = match used_graph_element_ids {
                    Some(value) => Some(Some(serde_json::from_value(value).map_err(|e| {
                        ApiError::InvalidArgument(format!(
                            "used_graph_element_ids does not match {{node_ids:[], edge_ids:[]}} shape: {e}"
                        ))
                    })?)),
                    None => None,
                };

                let updates = SessionQAUpdate {
                    feedback_text: feedback_text.map(Some),
                    feedback_score: feedback_score.map(Some),
                    used_graph_element_ids: used_graph_element_ids_typed,
                    ..Default::default()
                };

                sm.update_qa(Some(session_id), Some(&user_id_str), &qa_id, updates)
                    .await?;
            }

            Some(qa_id)
        }

        MemoryEntry::Trace(t) => {
            let TraceEntry {
                origin_function,
                status: trace_status,
                method_params,
                method_return_value,
                memory_query,
                memory_context,
                error_message,
                generate_feedback_with_llm,
            } = t;

            let trace_id = sm
                .add_agent_trace_step(
                    &user_id_str,
                    Some(session_id),
                    &origin_function,
                    &trace_status,
                    &memory_query,
                    &memory_context,
                    method_params.unwrap_or(serde_json::Value::Null),
                    method_return_value,
                    &error_message,
                    generate_feedback_with_llm,
                )
                .await?;

            Some(trace_id)
        }

        MemoryEntry::Feedback(f) => {
            let FeedbackEntry {
                qa_id,
                feedback_text,
                feedback_score,
            } = f;

            let ok = sm
                .add_feedback(
                    Some(session_id),
                    Some(&user_id_str),
                    &qa_id,
                    feedback_text.as_deref(),
                    feedback_score,
                )
                .await?;

            if !ok {
                status = RememberStatus::Errored;
                error = Some(format!(
                    "add_feedback: QA {qa_id} not found in session {session_id}"
                ));
            }
            // Python parity: entry_id is set to the input qa_id even on
            // not-found (remember.py:307: `result.entry_id = entry.qa_id`).
            Some(qa_id)
        }
    };

    info!(
        session_id = session_id,
        entry_type = entry_type_str,
        entry_id = entry_id.as_deref().unwrap_or(""),
        status = ?status,
        "remember_entry: dispatched typed memory entry"
    );

    let (dataset_name, dataset_id) = match dataset {
        Some(dataset) => (dataset.name, Some(dataset.id)),
        None => (dataset_name.to_string(), None),
    };
    Ok(RememberResult {
        status,
        dataset_name,
        dataset_id,
        session_ids: Some(vec![session_id.to_string()]),
        pipeline_run_id: None,
        elapsed_seconds: Some(start.elapsed().as_secs_f64()),
        content_hash: None,
        items_processed: 0,
        items: vec![],
        error,
        entry_type: Some(entry_type_str.to_string()),
        entry_id,
        cognify_result: None,
        improve: None,
        improve_error: None,
        after_run_error: None,
        improve_skipped: None,
        improve_launched: false,
    })
}

/// The writable dataset a typed entry in `session_id` targets, and whether
/// the session was already bound (then always to the returned dataset).
///
/// Python's `_resolve_entry_dataset` (`remember.py:539-584`): the session's
/// binding decides the target; only an unbound session addressed by name may
/// create a dataset. A bound or explicit id is checked only, so a refused
/// entry leaves no dataset behind. A missing dataset is refused exactly like
/// a forbidden one, so a caller who lost access cannot learn whether it still
/// exists. Python raises `ValueError` for a binding mismatch, which the HTTP
/// layer answers with 400: [`ApiError::InvalidArgument`] here.
async fn resolve_entry_dataset(
    access: &WriteAccess<'_>,
    session_id: &str,
    dataset_name: &str,
    dataset_id: Option<Uuid>,
) -> Result<(cognee_models::Dataset, bool), ApiError> {
    let bound_dataset_id = session_dataset_binding(access.db, session_id, access.owner_id).await?;

    if let (Some(requested), Some(bound)) = (dataset_id, bound_dataset_id)
        && requested != bound
    {
        return Err(ApiError::InvalidArgument(format!(
            "Session '{session_id}' is bound to dataset {bound}, not {requested}"
        )));
    }

    let Some(target_dataset_id) = dataset_id.or(bound_dataset_id) else {
        // Python's `resolve_authorized_user_datasets` refuses such a name with
        // `check_dataset_name`'s `ValueError` (`resolve_authorized_user_datasets.py:51-52`,
        // `check_dataset_name.py` @8c75d39bc). Python checks after it has
        // found or created the dataset, so it leaves a new one behind; this
        // refuses before the create.
        cognee_ingestion::check_dataset_name(dataset_name)
            .map_err(|e| ApiError::InvalidArgument(e.to_string()))?;
        return Ok((access.by_name_or_create(dataset_name).await?, false));
    };

    let dataset = access
        .by_id(target_dataset_id, |id| {
            ApiError::PermissionDenied(format!("write permission denied on dataset '{id}'"))
        })
        .await?;

    // An explicit id takes precedence over the name and already matched the
    // binding.
    if dataset_id.is_none()
        && bound_dataset_id.is_some()
        && dataset_name != crate::config::DEFAULT_DATASET_NAME
        && dataset_name != dataset.name
    {
        return Err(ApiError::InvalidArgument(format!(
            "Session '{session_id}' is bound to dataset '{}', not '{dataset_name}'",
            dataset.name
        )));
    }
    Ok((dataset, bound_dataset_id.is_some()))
}

/// The dataset a session write targets, as [`resolve_session_dataset`]
/// resolves it.
#[derive(Debug, Clone)]
pub struct SessionDataset {
    /// The writable dataset the write targets.
    pub dataset: cognee_models::Dataset,
    /// The session was already bound, always to [`Self::dataset`]. Pass it to
    /// [`bind_session_dataset`].
    pub was_bound: bool,
}

/// The writable dataset a session write in `session_id` targets: Python's
/// `_resolve_entry_dataset` (`remember.py:539-584` @8c75d39bc), which both the
/// typed-entry path ([`remember_entry`]) and the plain session write of
/// `remember(data, session_id=…)` (`remember.py:2268-2282`) call.
///
/// A bound session targets its binding, an unbound one `dataset_id` or else
/// `dataset_name` (created for the caller, and with an ACL granted to it,
/// when missing; a name with a dot or a space is [`ApiError::InvalidArgument`]
/// `"Dataset name cannot contain spaces or dots."`, before anything is
/// created). The caller must hold `write` on the dataset
/// ([`ApiError::PermissionDenied`], also for an unknown id). On a bound
/// session a `dataset_id` that disagrees with the binding is
/// [`ApiError::InvalidArgument`], and so is a `dataset_name` other than the
/// binding's when no `dataset_id` is given, except the
/// [`DEFAULT_DATASET_NAME`](crate::config::DEFAULT_DATASET_NAME). The
/// messages are Python's `ValueError` texts.
///
/// With `acl_db` the grant is checked through the ACL; without one,
/// ownership in `tenant_id` stands in for it. A dataset created here is
/// granted (with `acl_db`) to `parent_user_id` too, the human owner of an
/// agent/service caller, as Python's `create_authorized_dataset` does; pass an
/// already-resolved parent (OSS has no user store), or `None`. Nothing is
/// bound here: bind with [`bind_session_dataset`] once the write is going to
/// happen.
#[allow(
    clippy::too_many_arguments,
    reason = "the stores, the caller's identity and the request's dataset reference, each a separate value"
)]
pub async fn resolve_session_dataset(
    db: &dyn RelationalDb,
    acl_db: Option<&dyn AclDb>,
    dataset_locks: &DatasetLocks,
    session_id: &str,
    owner_id: Uuid,
    tenant_id: Option<Uuid>,
    parent_user_id: Option<Uuid>,
    dataset_name: &str,
    dataset_id: Option<Uuid>,
) -> Result<SessionDataset, ApiError> {
    let access = WriteAccess {
        db,
        acl: acl_db,
        locks: dataset_locks,
        owner_id,
        tenant_id,
        parent_user_id,
        internal: ApiError::Ingestion,
    };
    let (dataset, was_bound) =
        resolve_entry_dataset(&access, session_id, dataset_name, dataset_id).await?;
    Ok(SessionDataset { dataset, was_bound })
}

/// Bind `session_id` to `dataset_id` (or keep its binding) before a session
/// write: Python's `_bind_session_dataset` (`remember.py:587-607`).
///
/// The upsert bumps the session's activity, binds an unbound session and
/// keeps an existing binding. A session that was unbound is re-read: a
/// concurrent writer may have bound it to another dataset first, and this
/// entry would then land in a dataset the session never reads; that is
/// [`ApiError::InvalidArgument`] (Python's `ValueError`). A failed upsert is
/// [`ApiError::Ingestion`].
pub async fn bind_session_dataset(
    db: &dyn RelationalDb,
    session_id: &str,
    owner_id: Uuid,
    dataset_id: Uuid,
    was_bound: bool,
) -> Result<(), ApiError> {
    SessionLifecycleDb::ensure_and_touch_session(
        db,
        session_id,
        owner_id,
        Some(dataset_id),
        // Python's remember path never passes agent_id; the agents registry
        // fills it via set_session_agent (SDK-1917).
        None,
    )
    .await
    .map_err(|e| ApiError::Ingestion(format!("session binding failed: {e}")))?;
    if !was_bound && session_dataset_binding(db, session_id, owner_id).await? != Some(dataset_id) {
        return Err(ApiError::InvalidArgument(
            "Session is already bound to another dataset or cannot be bound".to_string(),
        ));
    }
    Ok(())
}

/// The dataset `session_id` of `owner_id` is bound to; `None` for a session
/// with no row or no binding.
async fn session_dataset_binding(
    db: &dyn RelationalDb,
    session_id: &str,
    owner_id: Uuid,
) -> Result<Option<Uuid>, ApiError> {
    let row = SessionLifecycleDb::get_session_row(
        db,
        session_id,
        owner_id,
        &[],
        false,
        // Only the binding is read; the effective status is not.
        cognee_database::DEFAULT_ABANDON_AFTER_SECONDS,
    )
    .await
    .map_err(|e| ApiError::Ingestion(format!("session lookup failed: {e}")))?;
    row.and_then(|row| row.record.dataset_id)
        .map(|hex| {
            Uuid::parse_str(&hex).map_err(|e| {
                ApiError::Ingestion(format!(
                    "session '{session_id}' has an invalid dataset_id '{hex}': {e}"
                ))
            })
        })
        .transpose()
}

// ---------------------------------------------------------------------------
// Unit tests
// ---------------------------------------------------------------------------

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code — panics are acceptable failures"
)]
mod tests {
    use super::*;

    // Python `remember.py`: `auto_improve = self_improvement and
    // auto_improve_enabled()`, the one gate of both paths.
    #[test]
    fn auto_improve_needs_self_improvement_and_auto_enabled() {
        let enabled = ImproveConfig::default();
        assert!(enabled.auto_enabled, "Python's default");
        let disabled = ImproveConfig {
            auto_enabled: false,
            ..ImproveConfig::default()
        };
        assert_eq!(
            auto_improve_config(true, Some(enabled.clone())),
            Some(enabled.clone())
        );
        assert_eq!(auto_improve_config(false, Some(enabled)), None);
        assert_eq!(auto_improve_config(true, Some(disabled)), None);
        assert_eq!(auto_improve_config(true, None), None);
    }

    #[test]
    fn remember_status_serde_roundtrip_errored() {
        let s = RememberStatus::Errored;
        let j = serde_json::to_string(&s).expect("serialize");
        assert_eq!(j, "\"PipelineRunErrored\"");
        let back: RememberStatus = serde_json::from_str(&j).expect("deserialize");
        assert_eq!(back, RememberStatus::Errored);
    }

    #[test]
    fn remember_status_serializes_to_pipeline_run_camelcase() {
        // Decision 15 (LIB-06): library status emits CamelCase
        // "PipelineRun*" / "SessionStored" — matches the
        // `cognee_core::PipelineRunStatus` family. HTTP-side translation
        // (E-01) maps these to Python's lowercase wire format.
        assert_eq!(
            serde_json::to_string(&RememberStatus::Started).expect("ser"),
            "\"PipelineRunStarted\""
        );
        assert_eq!(
            serde_json::to_string(&RememberStatus::Completed).expect("ser"),
            "\"PipelineRunCompleted\""
        );
        assert_eq!(
            serde_json::to_string(&RememberStatus::Errored).expect("ser"),
            "\"PipelineRunErrored\""
        );
        assert_eq!(
            serde_json::to_string(&RememberStatus::SessionStored).expect("ser"),
            "\"SessionStored\""
        );
    }

    #[test]
    fn remember_status_deserializes_from_pipeline_run_camelcase() {
        for (s, expected) in [
            ("\"PipelineRunStarted\"", RememberStatus::Started),
            ("\"PipelineRunCompleted\"", RememberStatus::Completed),
            ("\"PipelineRunErrored\"", RememberStatus::Errored),
            ("\"SessionStored\"", RememberStatus::SessionStored),
        ] {
            let got: RememberStatus = serde_json::from_str(s).expect("deserialize");
            assert_eq!(got, expected, "for input {s}");
        }
    }

    #[test]
    fn remember_status_from_pipeline_run_status_translation_table() {
        use cognee_core::pipeline::PipelineRunStatus;
        // Exhaustive match — adding a variant to PipelineRunStatus forces
        // this test to be updated.
        assert_eq!(
            RememberStatus::from(PipelineRunStatus::Started),
            RememberStatus::Started
        );
        assert_eq!(
            RememberStatus::from(PipelineRunStatus::Completed),
            RememberStatus::Completed
        );
        assert_eq!(
            RememberStatus::from(PipelineRunStatus::Errored),
            RememberStatus::Errored
        );
    }

    #[test]
    fn remember_result_elapsed_seconds_serializes_as_null_when_none() {
        let mut r = sample_result(RememberStatus::Completed);
        r.elapsed_seconds = None;
        let v = r.to_dict();
        let obj = v.as_object().expect("object");
        assert!(
            obj.contains_key("elapsed_seconds"),
            "elapsed_seconds key should be present even when None (Python parity)"
        );
        assert!(
            obj.get("elapsed_seconds").is_some_and(|v| v.is_null()),
            "elapsed_seconds should serialize as null when None"
        );
    }

    #[test]
    fn is_success_completed_and_session_stored() {
        let mut r = sample_result(RememberStatus::Completed);
        assert!(r.is_success());
        assert!(r.done());

        r.status = RememberStatus::SessionStored;
        assert!(r.is_success());
        assert!(r.done());
    }

    #[test]
    fn is_success_errored() {
        let r = sample_result(RememberStatus::Errored);
        assert!(!r.is_success());
        // done() is always true — every status is terminal.
        assert!(r.done());
    }

    #[test]
    fn all_statuses_are_done() {
        for status in [
            RememberStatus::Completed,
            RememberStatus::Errored,
            RememberStatus::SessionStored,
        ] {
            let r = sample_result(status);
            assert!(r.done(), "expected done() == true for {status:?}");
        }
    }

    #[test]
    fn display_format_has_status_and_dataset() {
        let r = sample_result(RememberStatus::Completed);
        let text = format!("{r}");
        assert!(text.contains("RememberResult("));
        assert!(text.contains("status=Completed"));
        assert!(text.contains("dataset="));
        assert!(text.ends_with(')'));
    }

    #[test]
    fn to_dict_omits_skipped_fields() {
        let r = sample_result(RememberStatus::Completed);
        let v = r.to_dict();
        assert!(v.is_object());
        let obj = v.as_object().expect("object");
        assert!(obj.contains_key("status"));
        assert!(obj.contains_key("dataset_name"));
        // cognify_result is #[serde(skip)]; the improve fields appear only when set
        assert!(!obj.contains_key("cognify_result"));
        for absent in [
            "improve",
            "improve_error",
            "after_run_error",
            "improve_skipped",
        ] {
            assert!(!obj.contains_key(absent), "{absent}");
        }
    }

    #[test]
    fn display_formats_single_session_id() {
        let mut r = sample_result(RememberStatus::SessionStored);
        r.session_ids = Some(vec!["sess-123".to_string()]);
        let text = format!("{r}");
        assert!(text.contains("session_id=\"sess-123\""));
        assert!(!text.contains("session_ids="));
    }

    fn sample_result(status: RememberStatus) -> RememberResult {
        RememberResult {
            status,
            dataset_name: "main_dataset".to_string(),
            dataset_id: None,
            session_ids: None,
            pipeline_run_id: None,
            elapsed_seconds: Some(1.23),
            content_hash: None,
            items_processed: 0,
            items: Vec::new(),
            error: None,
            entry_type: None,
            entry_id: None,
            cognify_result: None,
            improve: None,
            improve_error: None,
            after_run_error: None,
            improve_skipped: None,
            improve_launched: false,
        }
    }
}
