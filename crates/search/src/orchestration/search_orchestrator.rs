use super::concurrent_session::{self, SessionSearchMode};
use super::conversational_query::{
    MAX_CONVERSATIONAL_QUERY_CHARS, build_conversational_query, normalize_query,
};
use crate::graph_warmup::{CacheKey, GraphWarmup, WarmupProbe};
use crate::orchestration::hybrid_fallback::{passed_graph_only_knob, requested_graph_only_filter};
use crate::orchestration::search_history::{
    HistoryRow, history_query_type, history_row, log_history_row,
};
use crate::orchestration::{SearchTypeRegistry, prepare_search_result};
use crate::query_router::RoutingConstraints;
use crate::retrievers::DatasetScoping;
use crate::types::{
    SearchContext, SearchError, SearchOutput, SearchParams, SearchPrompt, SearchRequest,
    SearchResponse, SearchType,
};
use crate::utils::evidence::append_source_evidence_text;
use cognee_database::{AclDb, IngestDb, SearchHistoryDb, SearchHistoryEntry};
use cognee_llm::{Llm, Message, MessageRole};
use cognee_models::dataset_scope::with_dataset;
use cognee_session::{
    ActiveContextSelection, SessionContext, SessionManager, UsedGraphElementIds,
    build_active_context_selection_safe, stamp_served_entries,
};
use futures::StreamExt;
use std::collections::HashMap;
use std::sync::Arc;

/// What [`SearchOrchestrator::load_turn_snapshot`] reads.
struct TurnSnapshot {
    session: SessionContext,
    entries: Vec<cognee_session::SessionQAEntry>,
    rows: Vec<cognee_session::SessionContextRow>,
}

/// Retrieve for a session turn the way Python's concurrent turn does: the raw
/// question and, when the last two turns give it something to add, a bounded
/// conversational rewrite, merged by the retriever
/// ([`SearchRetriever::merge_session_contexts`]). The rewrite lane is skipped
/// when it would be the raw question again. A failed lane fails open to the
/// other; only both failing is an error, the raw lane's.
pub(crate) async fn retrieve_session_context(
    retriever: &crate::retrievers::SearchRetrieverRef,
    query: &str,
    session: &SessionContext,
    params: &SearchParams,
) -> Result<SearchContext, SearchError> {
    let conversational =
        build_conversational_query(query, &session.recent_qas, MAX_CONVERSATIONAL_QUERY_CHARS);
    if conversational.is_empty() || conversational == normalize_query(query) {
        // A lone lane still goes through the merge, which trims it to top_k.
        let raw = retriever.get_context(query, params).await?;
        return Ok(retriever.merge_session_contexts(Some(raw), None, params));
    }
    let (raw, conversational) = tokio::join!(
        retriever.get_context(query, params),
        retriever.get_context(&conversational, params)
    );
    let (raw, conversational) = match (raw, conversational) {
        (Ok(raw), Ok(conversational)) => (Some(raw), Some(conversational)),
        (Ok(raw), Err(error)) => {
            tracing::warn!(%error, "conversational session retrieval lane failed open");
            (Some(raw), None)
        }
        (Err(error), Ok(conversational)) => {
            tracing::warn!(%error, "raw session retrieval lane failed open");
            (None, Some(conversational))
        }
        (Err(error), Err(_)) => return Err(error),
    };
    Ok(retriever.merge_session_contexts(raw, conversational, params))
}

/// Fire-and-forget product analytics event for the start of a search.
///
/// Mirrors Python `send_telemetry("cognee.search EXECUTION STARTED", ...)`
/// from `cognee/api/v1/search/search.py:74`. Called once at the top of
/// [`SearchOrchestrator::search`] so the event fires unconditionally
/// (including on early-return error paths) — matching Python's
/// behaviour where `EXECUTION STARTED` is emitted before any work.
#[cfg(feature = "telemetry")]
fn emit_search_started(request: &SearchRequest) {
    cognee_telemetry::send_telemetry(
        "cognee.search EXECUTION STARTED",
        request.user_id,
        Some(serde_json::json!({
            "cognee_version": cognee_telemetry::cognee_version(),
            "tenant_id": cognee_telemetry::tenant_id_for_telemetry(None),
        })),
    );
}

#[cfg(not(feature = "telemetry"))]
#[inline]
fn emit_search_started(_request: &SearchRequest) {}

/// Fire-and-forget product analytics event for a successful search.
///
/// Mirrors Python `send_telemetry("cognee.search EXECUTION COMPLETED", ...)`
/// from `cognee/api/v1/search/search.py:115`. Called from each of the
/// `Ok(...)` return paths in [`SearchOrchestrator::search`] so a single
/// success emits exactly one analytics event.
#[cfg(feature = "telemetry")]
fn emit_search_completed(request: &SearchRequest) {
    cognee_telemetry::send_telemetry(
        "cognee.search EXECUTION COMPLETED",
        request.user_id,
        Some(serde_json::json!({
            "cognee_version": cognee_telemetry::cognee_version(),
            "tenant_id": cognee_telemetry::tenant_id_for_telemetry(None),
        })),
    );
}

#[cfg(not(feature = "telemetry"))]
#[inline]
fn emit_search_completed(_request: &SearchRequest) {}

/// The `(user_prompt, system_prompt)` pair out of a completion's messages —
/// the two fields an `only_context` response carries.
fn split_prompt_messages(messages: Option<Vec<Message>>) -> (Option<String>, Option<String>) {
    let Some(messages) = messages else {
        return (None, None);
    };
    let pick = |role: MessageRole| {
        messages
            .iter()
            .rev()
            .find(|message| message.role == role)
            .map(|message| message.content.clone())
    };
    (pick(MessageRole::User), pick(MessageRole::System))
}

/// Extract node/edge IDs from retrieved context items for the session cache.
///
/// Two orthogonal item shapes are folded in:
/// - **Graph-traversal items** (the graph-completion family, from
///   `ranked_edge_to_item`) carry top-level `source_id`/`target_id`
///   (→ `node_ids`) and the edge's `edge_object_id` (→ `edge_ids`), as
///   Python's `extract_from_edges` (`used_graph_elements.py:18-45`) records
///   node1/node2 and `attributes["edge_object_id"]`. Pure-RAG items carry
///   none, so they contribute nothing.
/// - **Hybrid items** are `"kind"`-tagged (chunk/entity/fact); their ids are
///   derived by [`extract_used_ids`] — chunk ids, entity ids and entity edge
///   endpoints as nodes, entity edges' `edge_object_id`s as edges. Facts are
///   excluded. This mirrors Python's hybrid `extract_context_object_ids`
///   (`hybrid/context.py:42-75`).
///
/// The result shape matches Python's `UsedGraphElementIds` dict.
///
/// [`extract_used_ids`]: crate::retrievers::extract_used_ids
fn build_used_graph_element_ids(
    search_type: SearchType,
    context: Option<&[crate::types::SearchItem]>,
) -> Option<UsedGraphElementIds> {
    let items = context?;
    let mut node_ids: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut edge_ids: std::collections::HashSet<String> = std::collections::HashSet::new();

    // RAG completion's items are scored chunks, not triplets: Python's
    // `CompletionRetriever.extract_context_object_ids` records each chunk's
    // `payload["id"]`, else its `id`, so feedback can weight (and preferences
    // can point at) the chunks an answer used.
    if search_type == SearchType::RagCompletion {
        node_ids.extend(items.iter().filter_map(|item| {
            item.payload
                .get("id")
                .and_then(|v| v.as_str())
                .map(str::to_string)
                .or_else(|| item.id.map(|id| id.to_string()))
        }));
    }

    for item in items {
        if let Some(src) = item.payload.get("source_id").and_then(|v| v.as_str()) {
            node_ids.insert(src.to_string());
        }
        if let Some(tgt) = item.payload.get("target_id").and_then(|v| v.as_str()) {
            node_ids.insert(tgt.to_string());
        }
        if let Some(eid) = item
            .payload
            .get("edge_object_id")
            .and_then(|v| v.as_str())
            .filter(|id| !id.is_empty())
        {
            edge_ids.insert(eid.to_string());
        }
    }

    // Fold in the hybrid (kind-tagged) ids. Safe on a mixed batch:
    // graph-traversal items carry no `"kind"`, so `extract_used_ids` skips
    // them, and a hybrid entity item has no top-level `edge_object_id`.
    let (hybrid_nodes, hybrid_edges) = crate::retrievers::extract_used_ids(items);
    node_ids.extend(hybrid_nodes);
    edge_ids.extend(hybrid_edges);

    if node_ids.is_empty() && edge_ids.is_empty() {
        None
    } else {
        let mut node_ids_vec: Vec<String> = node_ids.into_iter().collect();
        let mut edge_ids_vec: Vec<String> = edge_ids.into_iter().collect();
        node_ids_vec.sort();
        edge_ids_vec.sort();
        Some(UsedGraphElementIds {
            node_ids: node_ids_vec,
            edge_ids: edge_ids_vec,
        })
    }
}

pub struct SearchOrchestrator {
    registry: SearchTypeRegistry,
    database: Option<Arc<dyn SearchHistoryDb>>,
    dataset_resolver: Option<Arc<dyn IngestDb>>,
    /// ACL backend. When set it authorizes caller-supplied `dataset_ids` and
    /// dataset names, and scopes a search that names no dataset to every
    /// dataset the caller may read (see [`Self::search`]). `None` in OSS
    /// builds (this workspace ships no production `AclDb` impl): explicit
    /// filters then degrade to the ownership check and an unfiltered search
    /// stays unscoped, as Python's non-ACL mode is.
    acl_db: Option<Arc<dyn AclDb>>,
    session_manager: Option<Arc<SessionManager>>,
    llm: Option<Arc<dyn Llm>>,
    /// When `true`, `last_accessed` timestamps are updated on source Data records
    /// after each successful retrieval. Disabled by default to avoid unexpected
    /// write traffic on read-only deployments.
    enable_access_tracking: bool,
    /// Whether a session search detects feedback when the request leaves
    /// `auto_feedback_detection` unset.
    auto_feedback_default: bool,
    session_search_mode: SessionSearchMode,
    /// Stamped on every search's params while personalization is enabled.
    personalization: crate::user_preferences::PreferenceConfig,
    /// `feedback_influence` of a request that leaves it unset.
    default_feedback_influence: f32,
    /// System prompt file for requests that name neither a system prompt nor
    /// a prompt path.
    default_system_prompt_path: Option<String>,
    /// When `true` (the default), searches are recorded in the wired
    /// `database`'s search history.
    log_search_history: bool,
    /// Per-dataset storage (`ENABLE_BACKEND_ACCESS_CONTROL`): every dataset is
    /// searched in its own databases, one retriever run per dataset. See
    /// [`Self::with_per_dataset_storage`].
    per_dataset_storage: bool,
    /// What this deployment can run, for recall's routing. See
    /// [`Self::with_routing_constraints`].
    routing_constraints: RoutingConstraints,
    /// Recall's graph-readiness probe. `None`: recall never short-circuits.
    graph_warmup: Option<Arc<GraphWarmup>>,
}

/// One dataset's answer under per-dataset storage, or the single answer of a
/// shared-store search — Python's `SearchResultPayload` with its `dataset_id`,
/// `dataset_name`, `dataset_tenant_id` and `error`
/// (`cognee/modules/search/methods/search.py`, `_collect_dataset_results`).
#[derive(Debug, Clone)]
pub struct DatasetSearchResult {
    /// The dataset searched. `None` for a shared-store search that did not
    /// name exactly one dataset (Python: `dataset = search_datasets[0] if
    /// len(search_datasets) == 1 else None`).
    pub dataset_id: Option<uuid::Uuid>,
    /// The dataset's name, when a dataset resolver is wired.
    pub dataset_name: Option<String>,
    /// The dataset's tenant, when a dataset resolver is wired.
    pub dataset_tenant_id: Option<uuid::Uuid>,
    pub response: SearchResponse,
    /// Why this dataset had nothing to search (an empty graph or collection),
    /// when some other dataset did. Its `response` is then an empty result.
    pub error: Option<String>,
}

impl SearchOrchestrator {
    pub fn new(registry: SearchTypeRegistry) -> Self {
        Self {
            registry,
            database: None,
            dataset_resolver: None,
            acl_db: None,
            session_manager: None,
            llm: None,
            enable_access_tracking: false,
            auto_feedback_default: true,
            session_search_mode: SessionSearchMode::Concurrent,
            personalization: crate::user_preferences::PreferenceConfig::default(),
            default_feedback_influence: 0.0,
            default_system_prompt_path: None,
            log_search_history: true,
            per_dataset_storage: false,
            routing_constraints: RoutingConstraints::default(),
            graph_warmup: None,
        }
    }

    pub fn with_database(mut self, database: Arc<dyn SearchHistoryDb>) -> Self {
        self.database = Some(database);
        self
    }

    /// Add the `supports_assertion` source chunks of the graph edges in
    /// `evidence` (Python `graph_source_evidence`,
    /// `get_retriever_output.py:114-125`).
    ///
    /// Runs only when the search asked for references, names one dataset and
    /// used graph edges as context; it never fails the search, whatever the
    /// sidecar does.
    async fn add_source_evidence(
        &self,
        params: &SearchParams,
        evidence: &mut Vec<crate::types::EvidenceReference>,
    ) {
        let (Some(database), Some(dataset_id)) = (&self.database, params.dataset_id) else {
            return;
        };
        if !params.include_references
            || !evidence
                .iter()
                .any(|reference| reference.kind == crate::types::EvidenceKind::GraphEdge)
        {
            return;
        }
        let sources =
            crate::utils::evidence::graph_source_evidence(database.as_ref(), evidence, dataset_id)
                .await;
        evidence.extend(sources);
    }

    /// Wire in a metadata-DB-backed resolver so that `SearchRequest.datasets`
    /// (name strings) can be translated to UUIDs against the relational DB.
    /// Without a resolver, requests carrying `datasets` will be rejected with
    /// `SearchError::InvalidInput`.
    pub fn with_dataset_resolver(mut self, resolver: Arc<dyn IngestDb>) -> Self {
        self.dataset_resolver = Some(resolver);
        self
    }

    /// Wire in an ACL backend so caller-supplied `SearchRequest.dataset_ids`
    /// are authorized against the caller's `read` grants (direct, tenant and
    /// role) — Python's `get_specific_user_permission_datasets(user.id,
    /// "read", dataset_ids)`. Without one the orchestrator falls back to an
    /// ownership check when a `dataset_resolver` is wired, and passes the ids
    /// through unchecked when neither is.
    ///
    /// What the ACL does after authorizing depends on the storage mode:
    ///
    /// - **Per-dataset storage** ([`Self::with_per_dataset_storage`], on with
    ///   `ENABLE_BACKEND_ACCESS_CONTROL=true`): results are scoped to the
    ///   authorized datasets. A search that names no dataset is scoped to
    ///   every dataset the caller may read, and returns an empty result when
    ///   that set is empty. That is Python's ACL mode, where
    ///   `authorized_search(dataset_ids=None)` fans out over
    ///   `get_all_user_permission_datasets(user, "read")`. Such a search needs
    ///   `SearchRequest.user_id`.
    /// - **The shared store** (per-dataset storage off, the default): the ACL
    ///   is a gate, not a filter. The named datasets are authorized
    ///   (`PermissionDenied` if any is not readable), then **one unscoped
    ///   search** runs over the shared graph and vector stores, so results
    ///   are **not** narrowed to the authorized datasets and may come from
    ///   datasets the caller cannot read. A search that names no dataset runs
    ///   that same unscoped search. This is Python parity: Python authorizes
    ///   the requested datasets and, with `ENABLE_BACKEND_ACCESS_CONTROL` off,
    ///   runs one search with no dataset context (topoteretes/cognee@351fc327
    ///   `cognee/modules/search/methods/search.py:249-251`, `:566`,
    ///   `:592-638`; "Scoping to specific datasets requires
    ///   `ENABLE_BACKEND_ACCESS_CONTROL`", `:88-91`, `:152-156`).
    ///
    /// An embedder that needs results limited to the caller's datasets must
    /// therefore also turn on per-dataset storage
    /// (`ENABLE_BACKEND_ACCESS_CONTROL=true`); storage that cannot isolate
    /// datasets is then a hard error, never a silent fall-back to the shared
    /// store, as in Python (`cognee/context_global_variables.py:19-23`,
    /// `:81-169`). See `docs/configuration.md` § Per-dataset storage.
    pub fn with_acl_db(mut self, acl_db: Arc<dyn AclDb>) -> Self {
        self.acl_db = Some(acl_db);
        self
    }

    /// Whether an ACL backend is wired ([`Self::with_acl_db`]), i.e. whether
    /// the datasets a search names are authorized against the caller's
    /// grants. Results are scoped to the caller's readable datasets only
    /// under per-dataset storage; over the shared store one unscoped search
    /// runs after the check (Python parity, see [`Self::with_acl_db`]).
    pub fn has_acl_db(&self) -> bool {
        self.acl_db.is_some()
    }

    /// How the retriever registered for `search_type` can be restricted to
    /// datasets, or `None` when no retriever is registered for it (a search of
    /// that type fails with `UnsupportedSearchType`). For
    /// `HybridCompletion` this is the hybrid retriever's scoping; the
    /// `GraphCompletion` retriever it may fall back to is scoped the same way
    /// (`Membership`) in the built-in registry.
    pub fn dataset_scoping(&self, search_type: SearchType) -> Option<DatasetScoping> {
        self.registry
            .get(search_type)
            .ok()
            .map(|retriever| retriever.dataset_scoping())
    }

    /// Whether this orchestrator refuses a dataset-scoped search of
    /// `search_type`. Always `false`: a dataset scope is applied by searching
    /// each dataset's own databases (per-dataset storage) or not at all (the
    /// shared store, Python's non-ACL mode), never by filtering results on
    /// their dataset membership, so every type runs. Kept for callers that
    /// chose a search type around the old refusal.
    pub fn refuses_dataset_scope(&self, _search_type: SearchType) -> bool {
        false
    }

    /// Search every dataset in its own databases: per-dataset storage
    /// (`ENABLE_BACKEND_ACCESS_CONTROL`, `docs/design/per-dataset-storage.md`),
    /// with graph and vector engines that route through
    /// [`cognee_models::dataset_scope`].
    ///
    /// On: a search runs its retriever once per dataset, inside that
    /// dataset's scope, over the datasets it names (authorized as usual) or —
    /// naming none — every dataset the caller may read (the ACL's readable set,
    /// else the caller's own datasets in its tenant). One
    /// [`DatasetSearchResult`] per dataset ([`Self::search_datasets`]); every
    /// search type works and top-k is per dataset. Python's
    /// `search_in_datasets_context`.
    ///
    /// Off (the default): one unscoped search over the shared store, whatever
    /// datasets the request names — after the same permission check (Python's
    /// non-ACL branch, topoteretes/cognee@351fc327 `search.py:592-638`).
    /// This holds with an ACL attached too ([`Self::with_acl_db`]): it
    /// authorizes the named datasets but does not narrow the results to them,
    /// as in Python with `ENABLE_BACKEND_ACCESS_CONTROL` off. Results are limited to the
    /// caller's datasets only with this on.
    pub fn with_per_dataset_storage(mut self, enabled: bool) -> Self {
        self.per_dataset_storage = enabled;
        self
    }

    /// Whether [`Self::with_per_dataset_storage`] is on.
    pub fn per_dataset_storage(&self) -> bool {
        self.per_dataset_storage
    }

    /// Whether a search that names no dataset is limited to the datasets the
    /// caller may read, and so needs `SearchRequest::user_id`: under
    /// per-dataset storage, where there is no store outside a dataset.
    pub fn scopes_unfiltered_search(&self) -> bool {
        self.per_dataset_storage
    }

    pub fn with_session_manager(mut self, session_manager: Arc<SessionManager>) -> Self {
        self.session_manager = Some(session_manager);
        self
    }

    pub fn with_llm(mut self, llm: Arc<dyn Llm>) -> Self {
        self.llm = Some(llm);
        self
    }

    /// Enable access-timestamp tracking: after each retrieval, the `last_accessed`
    /// field on the source `Data` records will be updated.
    ///
    /// Requires an `IngestDb`-capable database to be wired in. When only a
    /// `SearchHistoryDb` is present the timestamps are logged at debug level
    /// rather than persisted.
    pub fn with_access_tracking(mut self) -> Self {
        self.enable_access_tracking = true;
        self
    }

    /// `(access tracking, auto-feedback default)`, for the builder's tests.
    #[cfg(test)]
    pub(crate) fn tuning_flags(&self) -> (bool, bool) {
        (self.enable_access_tracking, self.auto_feedback_default)
    }

    /// Whether session searches detect feedback in the user's message when a
    /// request leaves `auto_feedback_detection` unset (the `auto_feedback`
    /// setting). Detection also needs an LLM ([`Self::with_llm`]).
    pub fn with_auto_feedback_default(mut self, enabled: bool) -> Self {
        self.auto_feedback_default = enabled;
        self
    }

    pub fn with_session_search_mode(mut self, mode: SessionSearchMode) -> Self {
        self.session_search_mode = mode;
        self
    }

    /// Personalize searches for the requesting user (the
    /// `personalization_*` / `preference_*` settings): with `enabled`, their
    /// `prefers` weights re-rank graph and RAG retrieval and their preference
    /// text guides the completion. Off by default.
    pub fn with_personalization(
        mut self,
        personalization: crate::user_preferences::PreferenceConfig,
    ) -> Self {
        self.personalization = personalization;
        self
    }

    /// The feedback-weight influence of a request that leaves
    /// `feedback_influence` unset (Python's `default_feedback_influence`).
    pub fn with_default_feedback_influence(mut self, influence: f32) -> Self {
        self.default_feedback_influence = influence;
        self
    }

    /// The system prompt file used when a request names neither
    /// `system_prompt` nor `system_prompt_path` (the
    /// `default_system_prompt_path` setting). `None` leaves each retriever's
    /// own default.
    pub fn with_default_system_prompt_path(mut self, path: Option<String>) -> Self {
        self.default_system_prompt_path = path;
        self
    }

    /// Turn search-history recording on or off (`COGNEE_LOG_SEARCH_HISTORY`).
    pub fn with_search_history_logging(mut self, enabled: bool) -> Self {
        self.log_search_history = enabled;
        self
    }

    /// Set what this deployment can run: recall resolves its search type
    /// against it. The default allows everything; [`crate::SearchBuilder`]
    /// sets it from its LLM and `allow_cypher_query`.
    pub fn with_routing_constraints(mut self, constraints: RoutingConstraints) -> Self {
        self.routing_constraints = constraints;
        self
    }

    /// What this deployment can run, for recall's routing.
    pub fn routing_constraints(&self) -> RoutingConstraints {
        self.routing_constraints
    }

    /// What this call can run: [`Self::routing_constraints`], with
    /// `llm_available` read off the call's own LLM when it overrides the
    /// deployment's ([`crate::engine_override`]). Python builds the
    /// constraints from the call's `llm_config` the same way
    /// (`RoutingConstraints.from_config(llm_config)`, `query_router.py:67-90`),
    /// so a per-call LLM without a key makes completion types run with
    /// `only_context`, and a keyed one lifts a keyless deployment's limit.
    pub fn routing_constraints_for_call(&self) -> RoutingConstraints {
        let mut constraints = self.routing_constraints;
        if let Some(llm) = crate::engine_override::current_llm() {
            constraints.llm_available = llm.is_configured();
        }
        constraints
    }

    /// Give recall a graph-readiness probe, so a recall whose graph is not
    /// built yet can short-circuit (see [`Self::assess_memory_readiness`]).
    pub fn with_graph_warmup(mut self, warmup: Arc<GraphWarmup>) -> Self {
        self.graph_warmup = Some(warmup);
        self
    }

    /// Recall's graph-readiness probe, when one is wired.
    pub fn graph_warmup(&self) -> Option<&GraphWarmup> {
        self.graph_warmup.as_deref()
    }

    pub async fn get_history(
        &self,
        user_id: Option<uuid::Uuid>,
        limit: Option<usize>,
    ) -> Result<Vec<SearchHistoryEntry>, SearchError> {
        let Some(database) = &self.database else {
            return Ok(Vec::new());
        };

        Ok(database.get_history(user_id, limit).await?)
    }

    /// Register a community retriever by name.
    pub fn with_community_retriever(
        mut self,
        name: impl Into<String>,
        retriever: crate::retrievers::SearchRetrieverRef,
    ) -> Self {
        self.registry.register_named(name, retriever);
        self
    }

    /// Execute multiple search requests, routing each to its appropriate retriever.
    ///
    /// Returns one `SearchResponse` per request, in the same order.
    pub async fn search_batch(
        &self,
        requests: &[SearchRequest],
    ) -> Result<Vec<SearchResponse>, SearchError> {
        let mut responses = Vec::with_capacity(requests.len());
        for request in requests {
            let results = self.search_datasets_impl(request, true).await?;
            responses.push(merge_dataset_results(request, results));
        }
        Ok(responses)
    }

    /// The set of dataset ids `requester` may read: for authorizing explicit
    /// `SearchRequest.dataset_ids` and, with an ACL wired, as the scope of a
    /// search that names no dataset.
    ///
    /// One listing query, then membership-checked locally by the caller —
    /// deliberately not a per-id lookup. `dataset_ids` is client-supplied and
    /// unbounded, so a per-id loop lets any authenticated caller amplify one
    /// request into N database round-trips, and on an authorization path that
    /// is the wrong bound to hand the requester. The readable set is bounded
    /// by the caller's own grants (or data) instead. Same N+1 class as
    /// `has_edges` in #21. A caller asking for two ids against thousands of
    /// readable datasets fetches more rows than it needs; that trade-off is
    /// accepted — the requester must not get to choose how much work the
    /// authorization check costs.
    ///
    /// **ACL wired** — `AclDb::authorized_dataset_ids_in_tenant(requester,
    /// "read", tenant)`: direct, tenant and role grants, kept only where
    /// `dataset.tenant_id == tenant` (strict: `None` admits only datasets with
    /// no tenant). That is Python's `get_all_user_permission_datasets`
    /// (`cognee/modules/users/permissions/methods/get_all_user_permission_datasets.py:49-53@37f788bd2`), so it admits
    /// datasets *shared* with the caller, not only owned ones, but only in the
    /// caller's tenant (SDK-689: the grant listing alone spans every tenant
    /// the user belongs to). This is the intended production path.
    /// `tenant` is the caller's tenant (`SearchRequest::tenant_id`).
    ///
    /// **No ACL wired (OSS degradation)** — the datasets the requester owns,
    /// via `IngestDb::list_datasets_by_owner`. OSS ships no production `AclDb`
    /// impl (there is no `DatabaseConnection` blanket impl here), so ownership is the only signal
    /// available. It under-approximates Python in every "shared" case: a
    /// dataset granted `read` to the caller directly, to the caller's tenant,
    /// or to a role the caller holds is readable in Python but denied here.
    /// It also skips Python's check that the owner's own `read` grant is still
    /// present, so an owner whose grant was revoked is admitted here and
    /// denied in Python. Python's other filter — `dataset.tenant_id ==
    /// user.tenant_id` — **is** applied, via `tenant`, with the same strict
    /// equality as the ACL branch (`get_all_user_permission_datasets.py:49-53`,
    /// `cognee/modules/data/methods/get_dataset_ids.py:34` @37f788bd2):
    /// `list_datasets_by_owner` spans every tenant the owner appears in, and
    /// the bindings let one handle write under several (`add`'s `tenant` opt),
    /// so without it a caller scoped to tenant A could pass tenant B's dataset
    /// id and pass the check. `tenant: None` is a tenant-less caller and
    /// reaches only datasets that have no tenant.
    ///
    /// Callers gate on `acl_db.is_some() || dataset_resolver.is_some()` (the
    /// unfiltered-search scope on `acl_db.is_some()` alone); if
    /// neither is wired this returns an empty set, i.e. fails closed rather
    /// than open should that gate ever be removed.
    async fn readable_dataset_ids(
        &self,
        requester: uuid::Uuid,
        tenant: Option<uuid::Uuid>,
    ) -> Result<std::collections::HashSet<uuid::Uuid>, SearchError> {
        if let Some(acl) = self.acl_db.as_ref() {
            return Ok(acl
                .authorized_dataset_ids_in_tenant(requester, "read", tenant)
                .await?
                .into_iter()
                .collect());
        }
        if let Some(resolver) = self.dataset_resolver.as_ref() {
            return Ok(resolver
                .list_datasets_by_owner(requester)
                .await?
                .into_iter()
                .filter(|dataset| dataset.tenant_id == tenant)
                .map(|dataset| dataset.id)
                .collect());
        }
        Ok(std::collections::HashSet::new())
    }

    /// Fail with `PermissionDenied` if any of `ids` is outside the caller's
    /// readable set.
    ///
    /// Mirrors Python `get_specific_user_permission_datasets`
    /// (`get_specific_user_permission_datasets.py:30-38@37f788bd2`): it intersects the
    /// requested ids with `get_all_user_permission_datasets` and raises one
    /// `PermissionDeniedError` when the lengths differ — whether an id belongs
    /// to someone else or does not exist. Unknown and foreign ids stay
    /// indistinguishable on purpose, so the caller gets no existence oracle.
    ///
    /// Applied to **both** the caller's explicit `dataset_ids` and the ids that
    /// dataset *names* resolve to. Python reaches this same function on both
    /// paths — `get_authorized_existing_datasets` calls `get_dataset_ids` and
    /// then feeds the result straight into it
    /// (`get_authorized_existing_datasets.py:31-38@37f788bd2`) — and checking only the
    /// explicit-id path left a bypass: a caller whose `read` grant was revoked
    /// or never written was refused by id and served by name.
    async fn authorize_dataset_ids(
        &self,
        requester: uuid::Uuid,
        tenant: Option<uuid::Uuid>,
        ids: &[uuid::Uuid],
    ) -> Result<(), SearchError> {
        let readable = self.readable_dataset_ids(requester, tenant).await?;
        let denied: Vec<uuid::Uuid> = ids
            .iter()
            .copied()
            .filter(|id| !readable.contains(id))
            .collect();
        if !denied.is_empty() {
            // Log the specifics server-side; the error the caller sees
            // deliberately does not say which ids failed or why.
            tracing::warn!(
                requester = %requester,
                denied = ?denied,
                "dataset filter names datasets the caller may not read"
            );
            return Err(SearchError::PermissionDenied(
                "Request owner does not have necessary permission: [read] for all datasets requested."
                    .to_string(),
            ));
        }
        Ok(())
    }

    /// How ready the knowledge graph of `dataset_ids` (`None`: every dataset
    /// the caller can read) is, for recall's warm-up short-circuit. Only the
    /// datasets the caller can read are probed. A warm verdict is cached.
    ///
    /// Fails open: with no probe wired, or when probing fails, the graph is
    /// warm, so a broken probe never blocks a search.
    pub async fn assess_memory_readiness(
        &self,
        requester: uuid::Uuid,
        tenant: Option<uuid::Uuid>,
        dataset_ids: Option<&[uuid::Uuid]>,
    ) -> WarmupProbe {
        let Some(warmup) = self.graph_warmup.as_deref() else {
            return WarmupProbe::warm();
        };
        let key = CacheKey::new(requester, tenant, dataset_ids);
        if let Some(probe) = warmup.cached(&key) {
            return probe;
        }
        match self
            .probe_readiness(warmup, requester, tenant, dataset_ids)
            .await
        {
            Ok(probe) => {
                warmup.remember(key, &probe);
                probe
            }
            Err(error) => {
                tracing::warn!(%error, "graph warm-up probe failed; treating memory as warm");
                WarmupProbe::warm()
            }
        }
    }

    /// [`Self::assess_memory_readiness`] for the datasets a recall by
    /// `requester` names. They are checked and resolved as a search does, so
    /// a denied id or unknown names fail here, before probing; any other
    /// failure of that check reads as warm, leaving it to the search. `dataset_ids`
    /// wins over `datasets`; naming neither covers what the caller may read.
    pub async fn assess_recall_readiness(
        &self,
        requester: uuid::Uuid,
        tenant: Option<uuid::Uuid>,
        datasets: Option<&[String]>,
        dataset_ids: Option<&[uuid::Uuid]>,
    ) -> Result<WarmupProbe, SearchError> {
        let resolved = match self
            .authorize_and_resolve_datasets(Some(requester), tenant, datasets, dataset_ids)
            .await
        {
            Ok(resolved) => resolved,
            Err(
                error @ (SearchError::PermissionDenied(_)
                | SearchError::DatasetNotFound(_)
                | SearchError::InvalidInput(_)),
            ) => return Err(error),
            // Any other failure turns the guard off: the search makes the
            // real check, and reports it.
            Err(error) => {
                tracing::warn!(%error, "recall warm-up: dataset check failed; skipping the guard");
                return Ok(WarmupProbe::warm());
            }
        };
        let targets = resolved.or_else(|| {
            dataset_ids
                .filter(|ids| !ids.is_empty())
                .map(<[uuid::Uuid]>::to_vec)
        });
        Ok(self
            .assess_memory_readiness(requester, tenant, targets.as_deref())
            .await)
    }

    async fn probe_readiness(
        &self,
        warmup: &GraphWarmup,
        requester: uuid::Uuid,
        tenant: Option<uuid::Uuid>,
        dataset_ids: Option<&[uuid::Uuid]>,
    ) -> Result<WarmupProbe, SearchError> {
        // Nothing says which datasets the caller reads, so nothing can be
        // found cold.
        if self.acl_db.is_none() && self.dataset_resolver.is_none() {
            return Ok(WarmupProbe::warm());
        }
        let readable = self.readable_dataset_ids(requester, tenant).await?;
        let targets: Vec<uuid::Uuid> = match dataset_ids {
            None => readable.into_iter().collect(),
            Some(ids) => ids
                .iter()
                .copied()
                .filter(|id| readable.contains(id))
                .collect(),
        };
        warmup
            .probe(&targets)
            .await
            .map_err(|e| SearchError::DatabaseError(e.to_string()))
    }

    /// Check explicit `dataset_ids` against what the caller may read, and
    /// resolve dataset names, as a search does before it runs. `Some(ids)`:
    /// the names resolved to `ids`, which the search then runs over.
    async fn authorize_and_resolve_datasets(
        &self,
        user_id: Option<uuid::Uuid>,
        tenant_id: Option<uuid::Uuid>,
        datasets: Option<&[String]>,
        dataset_ids: Option<&[uuid::Uuid]>,
    ) -> Result<Option<Vec<uuid::Uuid>>, SearchError> {
        // Authorize caller-supplied dataset UUIDs. Python runs every explicit
        // id through `get_authorized_existing_datasets(dataset_ids, "read",
        // user)` → `get_specific_user_permission_datasets`, which lists the
        // caller's whole readable set via `get_all_user_permission_datasets`
        // (direct + tenant + role grants) and raises one
        // `PermissionDeniedError` when any requested id is not in it —
        // whether it belongs to someone else or does not exist
        // (`get_specific_user_permission_datasets.py:30-38`). The readable
        // set comes from `readable_dataset_ids`: the ACL when one is wired,
        // else the ownership fallback. Without either there is nothing to
        // check against and the ids pass through, which keeps in-process
        // embedders that never wired one working as before.
        // `Some(vec![])` names no dataset, like `None` (Python passes
        // `dataset_ids or None` down). What "no dataset named" means depends on
        // the mode — every dataset the caller may read under per-dataset
        // storage, one unscoped search over the shared store (with or without
        // an ACL, as in Python) — and is settled after name resolution below.
        if let Some(ids) = dataset_ids.filter(|ids| !ids.is_empty())
            && (self.acl_db.is_some() || self.dataset_resolver.is_some())
        {
            let requester = user_id.ok_or_else(|| {
                SearchError::InvalidInput(
                    "dataset_ids filter requires SearchRequest.user_id to authorize the caller"
                        .to_string(),
                )
            })?;
            self.authorize_dataset_ids(requester, tenant_id, ids)
                .await?;
        }

        // Resolve dataset names → UUIDs. Mirrors Python `cognee.search()`:
        //   - names resolve among the owner's datasets, then strict tenant
        //     equality `dataset.tenant_id == request.tenant_id` (`None` ⇔ a
        //     tenant-less row only) — Python `get_dataset_ids` lists the
        //     owner's datasets, filters names, then tenant
        //     (`cognee/modules/data/methods/get_dataset_ids.py:29-34@37f788bd2`).
        //     Owner-scoping alone let a name resolve to a row belonging to
        //     another tenant. Owner-scoping
        //     itself is deliberate and matches Python, whose docstring reads
        //     "If a user wants to write to a dataset he is not the owner of it
        //     must be provided through UUID" — do not widen it to shared
        //     datasets.
        //   - per-batch error: if ZERO names resolve → `DatasetNotFound`
        //     (Python `cognee/api/v1/search/search.py:356-362@37f788bd2`);
        //     partial misses are dropped and the search proceeds with the
        //     resolved subset, logging a warning. That matched Python at
        //     c0d18c8 (`get_dataset_ids` dropped them silently); Python
        //     37f788bd2 resolves names with `strict=True` and raises for any
        //     unresolved name (`get_dataset_ids.py:35-43`) — a divergence not
        //     changed here.
        //   - `datasets=Some(empty_vec)` is treated like `None`: no name
        //     resolution (Python's `if datasets:` short-circuits empty lists
        //     too); the request then counts as naming no dataset at all.
        //   - explicit `dataset_ids` always wins over `datasets`
        match (datasets, dataset_ids) {
            (Some(names), maybe_ids)
                if !names.is_empty() && maybe_ids.map(|v| v.is_empty()).unwrap_or(true) =>
            {
                let resolver = self.dataset_resolver.as_ref().ok_or_else(|| {
                    SearchError::InvalidInput(
                        "dataset name filter requested but no dataset resolver is wired \
                         into the SearchOrchestrator (call SearchBuilder::with_dataset_resolver)"
                            .to_string(),
                    )
                })?;
                let owner_id = user_id.ok_or_else(|| {
                    SearchError::InvalidInput(
                        "dataset name filter requires SearchRequest.user_id to identify the owner"
                            .to_string(),
                    )
                })?;

                // One tenant-strict point lookup per name: owner, name and
                // `dataset.tenant_id == request.tenant_id` with `None` ⇔ NULL —
                // Python's `get_dataset_ids` rule
                // (`get_dataset_ids.py:30-34@37f788bd2`). Not
                // the former tenant-loose name lookup (removed, SDK-936): it applied no
                // tenant predicate for `None`, and of two same-named rows it may return
                // the tenanted one the strict readable set excludes.
                let mut resolved = Vec::with_capacity(names.len());
                let mut missing = Vec::new();
                for name in names {
                    match resolver
                        .get_dataset_by_name_in_tenant(name, owner_id, tenant_id)
                        .await?
                    {
                        Some(ds) => resolved.push(ds.id),
                        None => missing.push(name.clone()),
                    }
                }

                if resolved.is_empty() {
                    // All requested names were unknown — Python raises
                    // DatasetNotFoundError("No datasets found.") here.
                    return Err(SearchError::DatasetNotFound(missing.join(", ")));
                }
                if !missing.is_empty() {
                    tracing::warn!(
                        missing = ?missing,
                        "some requested dataset names did not resolve; proceeding with the resolved subset"
                    );
                }

                // Authorize the resolved ids exactly as an explicitly-supplied
                // batch, because Python does: `get_authorized_existing_datasets`
                // pipes `get_dataset_ids(datasets, user)` straight into
                // `get_specific_user_permission_datasets`. That closes the
                // bypass a name-only path had — a name resolved on ownership
                // alone and reached the retriever without a `read` grant.
                //
                // Only when an `AclDb` is wired. Without one the check cannot
                // reject anything: `readable_dataset_ids` falls back to
                // `list_datasets_by_owner` filtered by strict tenant equality,
                // and the name resolution above applied the same owner and
                // strict tenant predicate (point lookups), so every resolved
                // id is in the set by construction. Running it anyway would add a full
                // owner-wide dataset listing to every name-scoped search for
                // a result that is provably `Ok(())`.
                if self.acl_db.is_some() {
                    self.authorize_dataset_ids(owner_id, tenant_id, &resolved)
                        .await?;
                }

                Ok(Some(resolved))
            }
            _ => Ok(None),
        }
    }

    /// Update `last_accessed` on the `Data` records a retrieval returned
    /// (the `enable_last_accessed` setting). Failures are logged, never
    /// surfaced: tracking must not fail the search.
    async fn track_access(&self, ctx: &SearchContext) {
        if ctx.is_empty() {
            return;
        }
        let Some(resolver) = &self.dataset_resolver else {
            // No IngestDb wired — log the accessed data IDs at debug level so
            // operators can see the tracking would have fired.
            let accessed_ids: Vec<&str> = ctx
                .iter()
                .filter_map(|item| item.payload.get("data_id").and_then(|v| v.as_str()))
                .collect();
            if !accessed_ids.is_empty() {
                tracing::debug!(
                    data_ids = ?accessed_ids,
                    "access tracking: would update last_accessed for {} data records \
                     but no IngestDb resolver is wired",
                    accessed_ids.len()
                );
            }
            return;
        };
        if let Err(e) = crate::utils::update_node_access_timestamps(resolver.as_ref(), ctx).await {
            tracing::warn!(
                error = %e,
                "access tracking: failed to persist last_accessed timestamps"
            );
        }
    }

    async fn resolve_retriever(
        &self,
        request: &SearchRequest,
    ) -> Result<crate::retrievers::SearchRetrieverRef, SearchError> {
        if let Some(ref custom_type) = request.custom_search_type {
            return self.registry.get_by_name(custom_type).ok_or_else(|| {
                SearchError::InvalidInput(format!(
                    "No custom retriever registered for '{custom_type}'"
                ))
            });
        }
        let retriever = self.registry.get(request.search_type)?;
        if request.search_type == SearchType::HybridCompletion {
            return self.hybrid_or_fallback(retriever, request).await;
        }
        Ok(retriever)
    }

    async fn hybrid_or_fallback(
        &self,
        hybrid: crate::retrievers::SearchRetrieverRef,
        request: &SearchRequest,
    ) -> Result<crate::retrievers::SearchRetrieverRef, SearchError> {
        if let Some(knob) = passed_graph_only_knob(request) {
            return Err(SearchError::InvalidHybridSearchConfig(format!(
                "{knob} requires search_type GRAPH_COMPLETION"
            )));
        }
        let reason = match requested_graph_only_filter(request, self.default_feedback_influence) {
            Some(filter) => Some(format!("{filter} is set")),
            None => hybrid.unavailable_reason().await,
        };
        if let Some(reason) = reason {
            tracing::warn!(
                %reason,
                "HYBRID_COMPLETION cannot serve this search; falling back to GRAPH_COMPLETION"
            );
            return self.registry.get(SearchType::GraphCompletion);
        }
        Ok(hybrid)
    }

    /// Execute a search: [`Self::search_datasets`], its per-dataset answers
    /// merged into one response ([`merge_dataset_results`]). A search of one
    /// dataset, or of the shared store, returns that one answer unchanged.
    pub async fn search(
        &self,
        request: &SearchRequest,
    ) -> Result<SearchResponse, crate::types::SearchError> {
        let results = self.search_datasets_impl(request, false).await?;
        Ok(merge_dataset_results(request, results))
    }

    /// Execute a search and return its answer per dataset.
    ///
    /// Under per-dataset storage ([`Self::with_per_dataset_storage`]) one
    /// entry per dataset searched, in request order (the readable set sorted,
    /// when the request names no dataset): Python's list of
    /// `SearchResultPayload`s. A dataset with nothing to search (an empty
    /// graph or collection) gets an empty result and its reason on
    /// [`DatasetSearchResult::error`]; the search fails with `NotFound` only
    /// when every dataset is in that state. Any other error fails the whole
    /// search. Over the shared store, the one unscoped answer.
    ///
    /// [`Self::search`] is this with the entries merged into one response.
    #[tracing::instrument(
        name = "cognee.search",
        skip(self, request),
        fields(
            cognee.search.type = %format!("{:?}", request.search_type),
            cognee.search.query.len = request.query_text.len(),
        )
    )]
    pub async fn search_datasets(
        &self,
        request: &SearchRequest,
    ) -> Result<Vec<DatasetSearchResult>, crate::types::SearchError> {
        self.search_datasets_impl(request, false).await
    }

    async fn search_datasets_impl(
        &self,
        request: &SearchRequest,
        is_batch: bool,
    ) -> Result<Vec<DatasetSearchResult>, crate::types::SearchError> {
        // Python's `cognee.search()` rejects these up front, for every search
        // type, before any retriever runs — and before `search()` emits its
        // "EXECUTION STARTED" telemetry event, so an invalid request sends none.
        crate::graph_retrieval::validate_neighborhood(
            request.neighborhood_depth,
            request.neighborhood_seed_top_k,
        )?;
        // `code_query` goes with CODE only (Python's `search()`,
        // `api/v1/search/search.py:282-286`).
        request.validate_code_query()?;
        // A bad `response_schema` is refused before any dataset is searched,
        // not when the first structured completion is asked for.
        if let Some(schema) = &request.response_schema {
            crate::response_schema::ResponseSchema::compile(schema)?;
        }

        emit_search_started(request);

        let defaulted_request;
        let request: &SearchRequest = if request.system_prompt.is_none()
            && request.system_prompt_path.is_none()
            && let Some(path) = &self.default_system_prompt_path
        {
            let mut clone = request.clone();
            clone.system_prompt_path = Some(path.clone());
            defaulted_request = clone;
            &defaulted_request
        } else {
            request
        };
        let auto_feedback = request
            .auto_feedback_detection
            .unwrap_or(self.auto_feedback_default);

        let retriever = self.resolve_retriever(request).await?;
        let search_type = retriever.search_type();
        let scoping = retriever.dataset_scoping();

        let resolved_request_owned;
        let resolved = self
            .authorize_and_resolve_datasets(
                request.user_id,
                request.tenant_id,
                request.datasets.as_deref(),
                request.dataset_ids.as_deref(),
            )
            .await?;
        let mut request: &SearchRequest = match resolved {
            Some(resolved) => {
                let mut clone = request.clone();
                clone.dataset_ids = Some(resolved);
                resolved_request_owned = clone;
                &resolved_request_owned
            }
            None => request,
        };

        // A request that names no dataset (no ids and no names, empty lists
        // included).
        let names_no_dataset = request.dataset_ids.as_ref().is_none_or(Vec::is_empty)
            && request.datasets.as_ref().is_none_or(Vec::is_empty);

        // Resolve the no-filter per-dataset scope before session preparation:
        // analysis must never read history before identity/authorization is
        // validated, and a caller with no readable datasets has no turn to run.
        let preflight_datasets = if self.per_dataset_storage
            && scoping != DatasetScoping::NotDatasetData
            && names_no_dataset
        {
            let requester = request.user_id.ok_or_else(|| {
                SearchError::InvalidInput(
                    "a search under per-dataset storage that names no dataset requires \
                     SearchRequest.user_id to find the datasets the caller may read"
                        .to_string(),
                )
            })?;
            let mut readable: Vec<_> = self
                .readable_dataset_ids(requester, request.tenant_id)
                .await?
                .into_iter()
                .collect();
            readable.sort_unstable();
            Some(readable)
        } else {
            None
        };
        if preflight_datasets.as_ref().is_some_and(Vec::is_empty) {
            // Python still records an unfiltered search when ACL resolution
            // leaves the caller with no readable datasets.  Keep this before
            // session preparation, but preserve the normal history pair.
            self.log_empty_scope_history(request).await;
            emit_search_completed(request);
            return Ok(Vec::new());
        }

        // A selecting retriever (FEELING_LUCKY) is resolved first, as in
        // Python, so its pick decides whether the search is session-aware and
        // serves the search.
        let retriever = match retriever.resolve_for_query(&request.query_text).await? {
            Some(selected) => selected,
            None => retriever,
        };

        // A search that names no session uses the default one when its
        // retriever prepares session turns (Python resolves it only in the
        // session-aware completion retrievers, via `resolve_session_id`).
        // Python gates it on a known user and an available session cache
        // (`is_session_available_for_completion`), so a sessionless search with
        // caching off or no user stays stateless.
        //
        // The id is scoped to the dataset when exactly one distinct dataset is
        // named, or exactly one is readable under per-dataset storage (Python
        // `current_dataset_id`). Divergences from Python, both because a
        // multi-dataset fan-out is one logical turn here: (1) a search over
        // several datasets uses the unscoped `default_session`, where
        // Python's access-control path runs one leg, and so one
        // `default_session_<id>`, per dataset (the HTTP router does the same
        // by issuing one leg per dataset); (2) a shared-store search naming no
        // dataset uses it too, where Python's non-access-control path scopes
        // to the user's only dataset.
        let session_defaulted_request;
        if request.session_id.is_none()
            && request.user_id.is_some()
            && retriever.supports_session_turn_preparation()
            && let Some(manager) = self.session_manager.as_ref().filter(|m| m.is_available())
        {
            let mut named: Vec<_> = request.dataset_ids.iter().flatten().copied().collect();
            named.sort_unstable();
            named.dedup();
            let single_dataset = match (named.as_slice(), &preflight_datasets) {
                ([only], _) => Some(*only),
                (_, Some(readable)) if readable.len() == 1 => Some(readable[0]),
                _ => None,
            };
            let mut clone = request.clone();
            clone.session_id = Some(manager.default_session_id_for(single_dataset));
            session_defaulted_request = clone;
            request = &session_defaulted_request;
        }

        // The concurrent runner is intentionally narrow, matching Python's
        // exact-type allowlist.
        if self.session_search_mode == SessionSearchMode::Concurrent
            && !self.per_dataset_storage
            && self
                .session_manager
                .as_ref()
                .is_some_and(|m| m.is_available())
            && self.llm.is_some()
            && concurrent_session::eligible(request, search_type, is_batch)
        {
            let user_id = request.user_id.ok_or_else(|| {
                SearchError::InvalidInput("concurrent session search requires a user".into())
            })?;
            let session_id = request.session_id.as_deref().ok_or_else(|| {
                SearchError::InvalidInput("concurrent session search requires a session".into())
            })?;
            let _turn_guard = cognee_session::lock_session_turn(user_id, session_id).await;
            let (response, finalize) = self
                .run_concurrent_session_turn(request, &retriever, search_type, auto_feedback)
                .await?;
            // A declined turn was already logged and announced by
            // `acknowledge_declined_turn`.
            if finalize {
                self.log_search_history(request, &response).await;
                emit_search_completed(request);
            }
            let dataset_id = match request.dataset_ids.as_deref() {
                Some([only]) => Some(*only),
                _ => None,
            };
            let (dataset_name, dataset_tenant_id) = self.dataset_label(dataset_id).await;
            return Ok(vec![DatasetSearchResult {
                dataset_id,
                dataset_name,
                dataset_tenant_id,
                response,
                error: None,
            }]);
        }

        // A per-dataset search owns one logical session turn around the whole
        // fan-out.  Snapshot once, start analysis now, and pass the same
        // completion history into every isolated dataset lane.  Persistence
        // remains below, after the ordered results have been merged.
        let fanout_concurrent = self.session_search_mode == SessionSearchMode::Concurrent
            && self.per_dataset_storage
            && scoping != DatasetScoping::NotDatasetData
            && self
                .session_manager
                .as_ref()
                .is_some_and(|m| m.is_available())
            && self.llm.is_some()
            && concurrent_session::eligible(request, search_type, is_batch);
        let mut fanout_turn_guard = None;
        let mut fanout_analysis = None;
        let mut fanout_session = None;
        let mut fanout_served_context_ids: Vec<String> = Vec::new();
        let mut fanout_commit_snapshot = None;

        // Python prepares one turn per dataset leg before a completion; Rust
        // deliberately runs one logical turn for the whole fan-out (a
        // documented divergence). A retriever that opts out
        // (`supports_session_turn_preparation`: the raw retrieval modes),
        // previews and batch searches skip this LLM call.
        let raw_request = request.clone();
        let prepared_request;
        let mut turn_prepared = false;
        if !fanout_concurrent
            && !is_batch
            && !request.only_context()
            && request.session_id.as_ref().is_some_and(|id| !id.is_empty())
            && retriever.supports_session_turn_preparation()
            && auto_feedback
            && let (Some(manager), Some(llm), Some(session_id)) =
                (&self.session_manager, &self.llm, &request.session_id)
        {
            let user_id = request.user_id.map(|id| id.to_string());
            let preparation = super::session_turn::prepare_session_turn(
                manager,
                llm.as_ref(),
                session_id,
                user_id.as_deref(),
                &request.query_text,
            )
            .await;
            turn_prepared = true;
            if !preparation.should_answer {
                let response = self
                    .acknowledge_declined_turn(
                        &raw_request,
                        search_type,
                        preparation.response_to_user,
                    )
                    .await;
                return Ok(vec![DatasetSearchResult {
                    dataset_id: None,
                    dataset_name: None,
                    dataset_tenant_id: None,
                    response,
                    error: None,
                }]);
            }
            // Retrieval and the answer use the effective query alone, as in
            // Python; storage and history keep the raw message.
            let mut clone = request.clone();
            clone.query_text = preparation.effective_query;
            prepared_request = clone;
            request = &prepared_request;
        }

        // A retriever whose results are not dataset data (feedback analysis)
        // reads no store, so it is never fanned out.
        if !self.per_dataset_storage || scoping == DatasetScoping::NotDatasetData {
            // The shared store: one unscoped search, whatever datasets the
            // request names, after the permission check above. Python's
            // non-ACL branch (351fc327 `search.py:592-638`): no dataset
            // context, and the result names the dataset only when exactly one
            // was searched. Nothing is filtered by dataset membership — that
            // could not be made tight (cognee-rs #290) and is what per-dataset
            // storage replaces.
            let response = self
                .run_search(
                    request,
                    &retriever,
                    search_type,
                    false,
                    true,
                    turn_prepared.then_some(raw_request.query_text.as_str()),
                    None,
                    false,
                )
                .await?;
            self.log_search_history(&raw_request, &response).await;
            emit_search_completed(request);
            let dataset_id = match request.dataset_ids.as_deref() {
                Some([only]) => Some(*only),
                _ => None,
            };
            let (dataset_name, dataset_tenant_id) = self.dataset_label(dataset_id).await;
            return Ok(vec![DatasetSearchResult {
                dataset_id,
                dataset_name,
                dataset_tenant_id,
                response,
                error: None,
            }]);
        }

        // Per-dataset storage: the datasets named (authorized above), or —
        // naming none — every dataset the caller may read. Python
        // (`search.py:174`) runs every search through `authorized_search`,
        // whose `get_authorized_existing_datasets(None, "read", user)` returns
        // `get_all_user_permission_datasets(user, "read")`
        // (`get_authorized_existing_datasets.py:41-43`), then searches each one
        // in its own database context (`search.py:429-453`).
        let datasets: Vec<uuid::Uuid> = if let Some(readable) = preflight_datasets {
            readable
        } else if names_no_dataset {
            let requester = request.user_id.ok_or_else(|| {
                SearchError::InvalidInput(
                    "a search under per-dataset storage that names no dataset requires \
                     SearchRequest.user_id to find the datasets the caller may read"
                        .to_string(),
                )
            })?;
            let mut readable: Vec<uuid::Uuid> = self
                .readable_dataset_ids(requester, request.tenant_id)
                .await?
                .into_iter()
                .collect();
            // Deterministic order: the set comes from a HashSet.
            readable.sort_unstable();
            readable
        } else {
            let mut seen = std::collections::HashSet::new();
            request
                .dataset_ids
                .clone()
                .unwrap_or_default()
                .into_iter()
                .filter(|id| seen.insert(*id))
                .collect()
        };

        if datasets.is_empty() {
            // The caller may read no dataset at all: nothing to search. Python
            // gathers zero per-dataset tasks and returns `[]`
            // (`search.py:503-504`); the query is still logged.
            self.log_empty_scope_history(request).await;
            emit_search_completed(request);
            return Ok(Vec::new());
        }

        // A per-dataset search of a sequential session is one logical turn:
        // its history and guidance are built once, so every dataset run
        // serves the same block and the turn records exactly the ids served.
        if !fanout_concurrent
            && !is_batch
            && !request.only_context()
            && request.session_id.is_some()
            && self.session_manager.is_some()
            && retriever.supports_session_turn_preparation()
        {
            let session = self.load_session_context(request, true).await;
            fanout_served_context_ids = session.served_context_ids.clone();
            fanout_session = Some(session);
        }

        if fanout_concurrent {
            let manager = Arc::clone(self.session_manager.as_ref().ok_or_else(|| {
                SearchError::InvalidInput("concurrent session search requires a manager".into())
            })?);
            let llm = Arc::clone(self.llm.as_ref().ok_or_else(|| {
                SearchError::InvalidInput("concurrent session search requires an LLM".into())
            })?);
            let session_id = request.session_id.clone().ok_or_else(|| {
                SearchError::InvalidInput("concurrent session search requires a session".into())
            })?;
            let user = request.user_id.ok_or_else(|| {
                SearchError::InvalidInput("concurrent session search requires a user".into())
            })?;
            fanout_turn_guard = Some(cognee_session::lock_session_turn(user, &session_id).await);
            let user_id = request.user_id.map(|id| id.to_string());
            let TurnSnapshot {
                session,
                entries,
                rows,
            } = self
                .load_turn_snapshot(&manager, request, &session_id, user_id.as_deref())
                .await;
            fanout_served_context_ids = session.served_context_ids.clone();
            fanout_session = Some(session);
            fanout_commit_snapshot = Some((
                Arc::clone(&manager),
                session_id.clone(),
                user_id.clone(),
                entries.clone(),
                rows.clone(),
            ));
            let query = request.query_text.clone();
            // A new task: it carries the call's per-call LLM only through
            // `propagate`.
            fanout_analysis = Some(concurrent_session::AbortOnDrop::new(tokio::spawn(
                crate::engine_override::propagate(async move {
                    if auto_feedback {
                        super::session_turn::prepare_concurrent_session_turn_from_snapshot(
                            llm.as_ref(),
                            &session_id,
                            &query,
                            &entries,
                            &rows,
                            std::time::Duration::from_secs(30),
                        )
                        .await
                    } else {
                        super::session_turn::SessionTurnPreparation::pass_through(&query)
                    }
                }),
            )));
        }

        // One run per dataset, each in its own scope: Python's `asyncio.gather`
        // over `_search_in_dataset_context`, here at most
        // `MAX_CONCURRENT_DATASETS` at a time (each first use opens, or
        // provisions, a dataset's stores), in request order. Collected first:
        // a lazy `Map` over `&Uuid` inside the stream defeats rustc's `Send`
        // inference in the HTTP handlers that await this (`implementation of
        // FnOnce is not general enough` in cognee-cloud-rs).
        // A CODE seed that one dataset cannot resolve says nothing about the
        // others: over several datasets it is that dataset's result, not a
        // failed search (Python's `_report_code_seed_miss`,
        // `modules/search/methods/search.py:523-565`).
        let soften_code_seed_misses = search_type == SearchType::Code && datasets.len() > 1;
        let runs: Vec<_> = datasets
            .iter()
            .copied()
            .map(|dataset_id| {
                let mut dataset_request = request.clone();
                dataset_request.dataset_ids = Some(vec![dataset_id]);
                dataset_request.datasets = None;
                let retriever = Arc::clone(&retriever);
                let session_snapshot = fanout_session.clone();
                async move {
                    let outcome = with_dataset(
                        dataset_id,
                        self.run_search(
                            &dataset_request,
                            &retriever,
                            search_type,
                            true,
                            false,
                            None,
                            session_snapshot.as_ref(),
                            fanout_concurrent,
                        ),
                    )
                    .await;
                    let label = self.dataset_label(Some(dataset_id)).await;
                    (dataset_id, label, outcome)
                }
            })
            .collect();
        let outcomes: Vec<_> = futures::stream::iter(runs)
            .buffered(MAX_CONCURRENT_DATASETS)
            .collect()
            .await;

        let mut results = Vec::with_capacity(outcomes.len());
        let mut no_data = Vec::new();
        for (dataset_id, (dataset_name, dataset_tenant_id), outcome) in outcomes {
            match outcome {
                Ok(mut response) => {
                    key_context_by_dataset(&mut response, dataset_id);
                    response.datasets = Some(vec![dataset_id]);
                    results.push(DatasetSearchResult {
                        dataset_id: Some(dataset_id),
                        dataset_name,
                        dataset_tenant_id,
                        response,
                        error: None,
                    });
                }
                // A dataset with nothing to search: Python's
                // `DatasetNoDataError`, which fails the search only when every
                // dataset is in that state (`_collect_dataset_results`).
                Err(SearchError::NotFound(reason)) => {
                    let label = dataset_name
                        .clone()
                        .unwrap_or_else(|| dataset_id.to_string());
                    no_data.push(format!("'{label}' (id: {dataset_id}): {reason}"));
                    let mut response = prepare_search_result(
                        search_type,
                        SearchOutput::Items(Vec::new()),
                        request.only_context().then(Vec::new),
                        Some(vec![dataset_id]),
                        request.only_context(),
                        request.use_combined_context(),
                        request.verbose(),
                    );
                    key_context_by_dataset(&mut response, dataset_id);
                    results.push(DatasetSearchResult {
                        dataset_id: Some(dataset_id),
                        dataset_name,
                        dataset_tenant_id,
                        response,
                        error: Some(reason),
                    });
                }
                Err(SearchError::Code(error))
                    if soften_code_seed_misses && error.is_seed_miss() =>
                {
                    results.push(DatasetSearchResult {
                        dataset_id: Some(dataset_id),
                        dataset_name,
                        dataset_tenant_id,
                        response: code_seed_miss_response(request, dataset_id, &error),
                        error: Some(error.python_str()),
                    });
                }
                Err(other) => {
                    if let Some(handle) = fanout_analysis.take() {
                        handle.abort();
                    }
                    return Err(other);
                }
            }
        }
        if no_data.len() == results.len() {
            if let Some(handle) = fanout_analysis.take() {
                handle.abort();
            }
            // One dataset searched: its own reason, as a shared-store search
            // reports it; the caller named (or was scoped to) that dataset.
            if let [only] = results.as_slice()
                && let Some(reason) = &only.error
            {
                return Err(SearchError::NotFound(reason.clone()));
            }
            let message = match no_data.as_slice() {
                [only] => format!("No searchable memory in dataset {only}"),
                all => format!(
                    "No searchable memory in any of the {} searched datasets:\n{}",
                    all.len(),
                    all.iter()
                        .map(|line| format!("- {line}"))
                        .collect::<Vec<_>>()
                        .join("\n")
                ),
            };
            return Err(SearchError::NotFound(message));
        }
        for result in &results {
            if let Some(reason) = &result.error {
                tracing::warn!(dataset_id = ?result.dataset_id, %reason, "dataset without searchable memory");
            }
        }

        let merged = merge_dataset_results(request, results.clone());
        if let Some(handle) = fanout_analysis {
            // No dataset produced an answer: there is no turn to commit or
            // acknowledge (Python skips both when the completion is empty).
            if !produced_answer(&merged.result) {
                handle.abort();
            } else {
                let mut preparation = match handle.join().await {
                    Some(Ok(preparation)) => preparation,
                    Some(Err(error)) => {
                        tracing::warn!(%error, "concurrent fan-out analysis task failed open");
                        super::session_turn::SessionTurnPreparation::pass_through(
                            &request.query_text,
                        )
                    }
                    None => {
                        tracing::warn!("concurrent fan-out analysis handle was unavailable");
                        super::session_turn::SessionTurnPreparation::pass_through(
                            &request.query_text,
                        )
                    }
                };
                if let Some((manager, session_id, user_id, entries, rows)) = fanout_commit_snapshot
                {
                    super::session_turn::commit_session_turn_analysis(
                        &manager,
                        &session_id,
                        user_id.as_deref(),
                        &request.query_text,
                        &mut preparation,
                        &entries,
                        &rows,
                    )
                    .await;
                }
                if !preparation.should_answer {
                    let response = self
                        .acknowledge_declined_turn(
                            &raw_request,
                            search_type,
                            preparation.response_to_user,
                        )
                        .await;
                    drop(fanout_turn_guard);
                    return Ok(vec![DatasetSearchResult {
                        dataset_id: None,
                        dataset_name: None,
                        dataset_tenant_id: None,
                        response,
                        error: None,
                    }]);
                }
            }
        }
        // An `only_context` result is a preview (a prompt or the context), not
        // an answer: nothing is written, as in the single-store run. Only the
        // session-aware completion paths record a turn in Python, so an
        // opted-out retriever (graph report, Cypher, ...) writes none.
        if !request.only_context() && retriever.supports_session_turn_preparation() {
            self.save_session_turn(
                &raw_request,
                search_type,
                &merged.result,
                merged_context(&merged).as_deref(),
                &fanout_served_context_ids,
            )
            .await;
        }
        self.log_search_history(&raw_request, &merged).await;
        emit_search_completed(request);
        drop(fanout_turn_guard);
        append_reference_text(&retriever, request, &mut results);
        Ok(results)
    }

    /// The name and tenant of `dataset_id`, when a dataset resolver is wired.
    async fn dataset_label(
        &self,
        dataset_id: Option<uuid::Uuid>,
    ) -> (Option<String>, Option<uuid::Uuid>) {
        let (Some(id), Some(resolver)) = (dataset_id, self.dataset_resolver.as_ref()) else {
            return (None, None);
        };
        match resolver.get_dataset(id).await {
            Ok(Some(dataset)) => (Some(dataset.name), dataset.tenant_id),
            _ => (None, None),
        }
    }

    /// One retriever run over whatever store the current scope reaches — the
    /// shared store, or one dataset's own under per-dataset storage.
    ///
    /// `keep_context`: fetch the context and keep it on the response, as a
    /// dataset-scoped search always returned its per-dataset context.
    ///
    /// `session_turn`: run the session side effects (saving the turn). Off
    /// for one dataset's run of a fan-out, which runs them once around all
    /// the runs instead.
    #[allow(clippy::too_many_arguments)]
    async fn run_search(
        &self,
        request: &SearchRequest,
        retriever: &crate::retrievers::SearchRetrieverRef,
        search_type: SearchType,
        keep_context: bool,
        session_turn: bool,
        raw_session_query: Option<&str>,
        session_snapshot: Option<&SessionContext>,
        conversational_retrieval: bool,
    ) -> Result<SearchResponse, crate::types::SearchError> {
        let mut params = SearchParams::from(request);
        params.personalization = Some(self.personalization).filter(|config| config.enabled);
        if params.feedback_influence.is_none() && self.default_feedback_influence > 0.0 {
            params.feedback_influence = Some(self.default_feedback_influence);
        }
        let include_context =
            request.only_context() || request.use_combined_context() || keep_context;
        let context = if include_context {
            let ctx = match session_snapshot {
                Some(session) if conversational_retrieval => {
                    retrieve_session_context(retriever, &request.query_text, session, &params)
                        .await?
                }
                _ => retriever.get_context(&request.query_text, &params).await?,
            };

            if self.enable_access_tracking {
                self.track_access(&ctx).await;
            }

            Some(ctx)
        } else {
            None
        };

        if request.only_context() {
            let output_context = context.unwrap_or_default();

            // What the completion would have sent instead of the bare context
            // (Python's `build_only_context_prompt`, `only_context_prompt.py`):
            // the same messages, built by the same code, with the session read
            // as it stands — no answer generated and no session write. Only
            // built when retrieval found something, so a miss stays detectable
            // and pays no session read; the session is read once and shared by
            // every dataset's prompt (Python's `SharedSessionHistory`).
            let mut session_context: Option<SessionContext> = None;
            let mut prompt_for = async |context: &SearchContext| {
                if context.is_empty() && !retriever.previews_empty_context(&params) {
                    return Ok::<_, SearchError>(None);
                }
                if session_context.is_none() {
                    // A preview reads the guidance the real completion would
                    // serve but never stamps it as served.
                    session_context = Some(
                        self.load_session_context(
                            request,
                            retriever.supports_session_turn_preparation(),
                        )
                        .await,
                    );
                }
                // Always `Some` here: the default is never built.
                let session = session_context.get_or_insert_with(SessionContext::default);
                retriever
                    .completion_messages(&request.query_text, context, session, &params)
                    .await
            };

            // One prompt from the whole context this run fetched. Under
            // per-dataset storage each dataset's run builds its own, and
            // `merge_dataset_results` collects them per dataset, as Python's
            // fan-out builds one per dataset.
            let messages = prompt_for(&output_context).await?;
            let (user_prompt, system_prompt) = split_prompt_messages(messages);

            // Python's `SearchResultPayload.result`: the user prompt when one
            // was built (the system prompt travels separately), else the
            // context — as the retriever's Python counterpart represents it.
            // A miss stays the bare (empty) context.
            let context_output = if user_prompt.is_none() && !output_context.is_empty() {
                retriever
                    .only_context_output(&request.query_text, &output_context, &params)
                    .await?
            } else {
                None
            };
            let result = match (&user_prompt, context_output) {
                (Some(prompt), _) => SearchOutput::Text(prompt.clone()),
                (None, Some(output)) => output,
                (None, None) => SearchOutput::Items(output_context.clone()),
            };
            // Python collects evidence in `only_context` runs too
            // (`get_retriever_output.py:114-125`): the artifacts the prompt
            // was built from. No answer exists to append reference text to.
            let mut evidence = context_evidence(retriever, &params, &output_context);
            self.add_source_evidence(&params, &mut evidence).await;
            let mut response = prepare_search_result(
                search_type,
                result,
                Some(output_context),
                request.dataset_ids.clone(),
                true,
                request.use_combined_context(),
                request.verbose(),
            );
            response.user_prompt = user_prompt;
            response.system_prompt = system_prompt;
            response.evidence = evidence;

            return Ok(response);
        }

        // A fan-out hands every dataset run the one snapshot its turn was
        // built from; the turn owner records it and stamps its served entries.
        let session_context = match session_snapshot {
            Some(snapshot) => snapshot.clone(),
            None => {
                self.load_session_context(request, retriever.supports_session_turn_preparation())
                    .await
            }
        };

        // When the orchestrator did not fetch the context above
        // (`include_context` is `only_context || use_combined_context ||
        // keep_context`, false on the default path), the retriever would
        // fetch it privately inside `get_completion`. Two things need that
        // context here, so it is fetched once and handed to `get_completion`
        // — every built-in retriever uses a provided context instead of
        // fetching its own, so the answer is unchanged and nothing is fetched
        // twice:
        //
        // - Access tracking (`enable_last_accessed`). Python updates
        //   `last_accessed` on every retrieval
        //   (`session_aware_completion.py`, after `get_retrieved_objects`), so
        //   a plain completion search with no dataset scope must track too.
        //   `Feedback` is skipped: its "context" is an LLM analysis of the
        //   message, carries no data ids, and fetching it would add an LLM
        //   call.
        // - P1-10 parity: an unscoped hybrid completion needs its retrieved
        //   context so the session cache can record `used_graph_element_ids`.
        //   Python's `HybridRetriever.get_completion` computes
        //   `extract_context_object_ids(retrieved_objects)` on EVERY
        //   completion path (`hybrid_retriever.py:242-296`). Scoped to the
        //   hybrid retriever and only when a session will actually be saved.
        let fetch_for_tracking =
            self.enable_access_tracking && retriever.search_type() != SearchType::Feedback;
        // TEMPORAL is hybrid underneath and inherits the same completion path
        // in Python (`TemporalHybridRetriever` subclasses `HybridRetriever`).
        let fetch_for_session = request.session_id.is_some()
            && self.session_manager.is_some()
            && matches!(
                retriever.search_type(),
                SearchType::HybridCompletion | SearchType::Temporal
            );
        // References are built from the context the completion read (Python's
        // `retrieved_objects`), so `include_references` fetches it here once
        // too. `Feedback` is skipped as above: its context is the LLM analysis.
        let fetch_for_references =
            params.include_references && retriever.search_type() != SearchType::Feedback;
        let context = if context.is_none()
            && (fetch_for_tracking || fetch_for_session || fetch_for_references)
        {
            let ctx = retriever.get_context(&request.query_text, &params).await?;
            // `context` is `None` only when `include_context` was false, so the
            // tracking above has not run for this search.
            if self.enable_access_tracking {
                self.track_access(&ctx).await;
            }
            Some(ctx)
        } else {
            context
        };

        let completion = retriever.get_completion(
            &request.query_text,
            context.clone(),
            &session_context,
            &params,
        );
        // Only the concurrent session-turn lane may stream (Python
        // `token_sink` docstring): sessionless and sequential runs stay silent.
        let output = if conversational_retrieval {
            cognee_llm::promote_answer_lane(completion).await?
        } else {
            completion.await?
        };

        // Python records a turn only on the session-aware completion paths, so
        // a retriever that opted out of turn preparation (graph report, Cypher,
        // natural language, ...) writes no QA row.
        if session_turn && retriever.supports_session_turn_preparation() {
            // The raw message is stored when the turn ran on a rewritten query.
            let mut stored = request.clone();
            if let Some(raw_query) = raw_session_query {
                stored.query_text = raw_query.to_string();
            }
            self.save_session_turn(
                &stored,
                search_type,
                &output,
                context.as_deref(),
                &session_context.served_context_ids,
            )
            .await;
        }

        // References come after the session write, so history keeps the bare
        // answer, as Python (the hook runs after the session-aware door has
        // saved it). A dataset fan-out (`keep_context`) saves the merged
        // answer later, so it appends the text itself once that is done
        // (`append_reference_text`).
        let mut evidence = context
            .as_ref()
            .map(|items| context_evidence(retriever, &params, items))
            .unwrap_or_default();
        self.add_source_evidence(&params, &mut evidence).await;
        let output = match context.as_ref() {
            Some(items) if !keep_context => {
                // Python: the retriever's own references first, then the
                // causal source block (`get_retriever_output.py:114-125`).
                let output = retriever.append_references(output, items, &params);
                append_source_evidence_text(output, &evidence)
            }
            _ => output,
        };
        let mut response = prepare_search_result(
            search_type,
            output,
            context.clone(),
            request.dataset_ids.clone(),
            false,
            request.use_combined_context(),
            request.verbose(),
        );
        response.evidence = evidence;
        // A dataset run keeps its context whatever `verbose` says, as a
        // dataset-scoped search always returned its per-dataset context.
        if keep_context && response.context.is_none() {
            response.context = context.map(|items| HashMap::from([(String::new(), items)]));
        }

        Ok(response)
    }

    /// Run analysis and the answer lane from the same pre-turn snapshot.
    /// Analysis writes are deliberately invisible to this answer and become
    /// guidance for the next serialized turn.
    async fn run_concurrent_session_turn(
        &self,
        request: &SearchRequest,
        retriever: &crate::retrievers::SearchRetrieverRef,
        search_type: SearchType,
        auto_feedback: bool,
    ) -> Result<(SearchResponse, bool), SearchError> {
        let mut params = SearchParams::from(request);
        params.personalization = Some(self.personalization).filter(|config| config.enabled);
        if params.feedback_influence.is_none() && self.default_feedback_influence > 0.0 {
            params.feedback_influence = Some(self.default_feedback_influence);
        }

        let manager = self.session_manager.as_ref().ok_or_else(|| {
            SearchError::InvalidInput("concurrent session search requires a manager".into())
        })?;
        let llm = self.llm.as_ref().ok_or_else(|| {
            SearchError::InvalidInput("concurrent session search requires an LLM".into())
        })?;
        let session_id = request.session_id.as_deref().ok_or_else(|| {
            SearchError::InvalidInput("concurrent session search requires a session".into())
        })?;
        let user_id = request.user_id.map(|id| id.to_string());

        // Snapshot every cache value before either lane starts.  In
        // particular, analysis must not perform a second `get_session` after
        // the answer lane has begun (Python's `load_turn_context` invariant).
        let TurnSnapshot {
            session,
            entries,
            rows,
        } = self
            .load_turn_snapshot(manager, request, session_id, user_id.as_deref())
            .await;

        let analysis_lane = async {
            if auto_feedback {
                super::session_turn::prepare_concurrent_session_turn_from_snapshot(
                    llm.as_ref(),
                    session_id,
                    &request.query_text,
                    &entries,
                    &rows,
                    std::time::Duration::from_secs(30),
                )
                .await
            } else {
                super::session_turn::SessionTurnPreparation::pass_through(&request.query_text)
            }
        };
        // Only this lane is promoted: `join!` polls both arms on one task, but the
        // promotion is scoped to the wrapped future, so the analysis lane never
        // sees the sink (Python's `active_token_sink` ContextVar).
        let answer_lane = cognee_llm::promote_answer_lane(async {
            let context =
                retrieve_session_context(retriever, &request.query_text, &session, &params).await?;
            if self.enable_access_tracking {
                self.track_access(&context).await;
            }
            let output = retriever
                .get_completion(
                    &request.query_text,
                    Some(context.clone()),
                    &session,
                    &params,
                )
                .await?;
            Ok::<_, SearchError>((context, output))
        });
        let (mut preparation, answer_result) = tokio::join!(analysis_lane, answer_lane);
        let (context, generated) = answer_result?;

        // No answer was produced (a completion retriever may deliberately
        // return no text on an empty context): there is no turn to commit,
        // acknowledge or record, as in Python.
        if !produced_answer(&generated) {
            let mut evidence = context_evidence(retriever, &params, &context);
            self.add_source_evidence(&params, &mut evidence).await;
            let mut response = prepare_search_result(
                search_type,
                generated,
                Some(context),
                request.dataset_ids.clone(),
                false,
                request.use_combined_context(),
                request.verbose(),
            );
            response.evidence = evidence;
            return Ok((response, true));
        }

        super::session_turn::commit_session_turn_analysis(
            manager,
            session_id,
            user_id.as_deref(),
            &request.query_text,
            &mut preparation,
            &entries,
            &rows,
        )
        .await;

        if !preparation.should_answer {
            let response = self
                .acknowledge_declined_turn(request, search_type, preparation.response_to_user)
                .await;
            return Ok((response, false));
        }

        self.save_session_turn(
            request,
            search_type,
            &generated,
            Some(&context),
            &session.served_context_ids,
        )
        .await;
        // After the session write, so history keeps the bare answer.
        let mut evidence = context_evidence(retriever, &params, &context);
        self.add_source_evidence(&params, &mut evidence).await;
        let generated = retriever.append_references(generated, &context, &params);
        let generated = append_source_evidence_text(generated, &evidence);
        let mut response = prepare_search_result(
            search_type,
            generated,
            Some(context),
            request.dataset_ids.clone(),
            false,
            request.use_combined_context(),
            request.verbose(),
        );
        response.evidence = evidence;
        Ok((response, true))
    }

    /// Finish a session turn that analysis declined to answer (feedback or
    /// guidance only): save the acknowledgement as the turn's QA (no context),
    /// record it in the search history and announce completion, as Python does
    /// for every result. Returns the acknowledgement response.
    async fn acknowledge_declined_turn(
        &self,
        request: &SearchRequest,
        search_type: SearchType,
        response_to_user: Option<String>,
    ) -> SearchResponse {
        let answer = SearchOutput::Text(response_to_user.unwrap_or_else(|| "Got it.".to_string()));
        self.save_session_turn(request, search_type, &answer, None, &[])
            .await;
        let response = prepare_search_result(
            search_type,
            answer,
            None,
            request.dataset_ids.clone(),
            false,
            request.use_combined_context(),
            request.verbose(),
        );
        self.log_search_history(request, &response).await;
        emit_search_completed(request);
        response
    }

    /// Save a session search's turn (Python `save_qa`), once per search. The
    /// stored context is always empty, as Python's (`summarize_context` is
    /// never on); an output with no answer text is not saved.
    ///
    /// `served_context_ids` are the guidance entries the answer was generated
    /// with, recorded as the turn's `used_session_context_ids` so the next
    /// turn's analysis can rate them; an acknowledgement passes none.
    async fn save_session_turn(
        &self,
        request: &SearchRequest,
        search_type: SearchType,
        output: &SearchOutput,
        context: Option<&[crate::types::SearchItem]>,
        served_context_ids: &[String],
    ) {
        let (Some(session_id), Some(sm)) = (&request.session_id, &self.session_manager) else {
            return;
        };
        let Some(answer) = session_answer(output) else {
            return;
        };
        let user_id_str = request.user_id.map(|id| id.to_string());

        // Collect node/edge IDs from the retrieved context items so the feedback
        // stage can trace which graph elements produced the answer.
        // Items from graph-traversal retrievers carry `source_id`/`target_id`
        // payload fields; pure-RAG items carry neither.
        let used_graph_element_ids = build_used_graph_element_ids(search_type, context);

        let _ = sm
            .save_qa(
                Some(session_id),
                user_id_str.as_deref(),
                &request.query_text,
                &answer,
                Some(""),
                used_graph_element_ids,
                Some(served_context_ids.to_vec()),
            )
            .await;
        // The answer was generated with these entries in its prompt.
        stamp_served_entries(
            sm.as_ref(),
            session_id,
            user_id_str.as_deref(),
            served_context_ids,
        )
        .await;
    }

    /// Everything one concurrent turn reads from the session cache, in one
    /// pass: the completion history, the last two Q&A turns (the analysis's
    /// previous turn and the conversational retrieval's context, Python's
    /// `get_session(last_n=2)`: the whole session is never loaded), the
    /// context rows and the guidance. A failed read is an empty one, so the
    /// turn still answers without session extras.
    async fn load_turn_snapshot(
        &self,
        manager: &SessionManager,
        request: &SearchRequest,
        session_id: &str,
        user_id: Option<&str>,
    ) -> TurnSnapshot {
        let (history, recent, rows, (guidance, served_context_ids)) = tokio::join!(
            manager.load_history_both(Some(session_id), user_id),
            manager.get_latest_session_entries(
                Some(session_id),
                user_id,
                concurrent_session::RECENT_QA_TURNS
            ),
            manager.get_session_context_entries(Some(session_id), user_id),
            self.session_guidance(request, &request.query_text)
        );
        let (history, formatted_history) = history.unwrap_or_default();
        let entries = recent.unwrap_or_default();
        TurnSnapshot {
            session: SessionContext {
                session_id: Some(session_id.to_owned()),
                history,
                formatted_history,
                recent_qas: entries
                    .iter()
                    .map(|entry| (entry.question.clone(), entry.answer.clone()))
                    .collect(),
                guidance,
                served_context_ids,
            },
            entries,
            rows: rows.unwrap_or_default(),
        }
    }

    /// The session layer a completion carries: the conversation history and,
    /// when the retriever serves guidance (`with_guidance`), the turn's
    /// guidance. Read-only: the served entries are stamped by
    /// [`Self::save_session_turn`] once an answer is recorded.
    async fn load_session_context(
        &self,
        request: &SearchRequest,
        with_guidance: bool,
    ) -> SessionContext {
        let user_id_str = request.user_id.map(|id| id.to_string());
        if let (Some(session_id), Some(sm)) = (&request.session_id, &self.session_manager) {
            let (history, formatted_history) = sm
                .load_history_both(Some(session_id), user_id_str.as_deref())
                .await
                .unwrap_or_default();
            let (guidance, served_context_ids) = if with_guidance {
                self.session_guidance(request, &request.query_text).await
            } else {
                (None, Vec::new())
            };

            SessionContext {
                session_id: Some(session_id.clone()),
                history,
                formatted_history,
                recent_qas: Vec::new(),
                guidance,
                served_context_ids,
            }
        } else {
            SessionContext {
                session_id: request.session_id.clone(),
                ..SessionContext::default()
            }
        }
    }

    /// The guidance of one session turn, built once from the stored entries
    /// and gated as in Python: with auto feedback on, the active guidance
    /// entries (ranked against `query` and budgeted); with it off, no stored
    /// entry is served and only the user's durable preferences render. `None`
    /// without a session. Read-only: the entries are stamped served when the
    /// turn is recorded ([`Self::save_session_turn`]), not when built, so a
    /// search that ends without an answer marks nothing served.
    async fn session_guidance(
        &self,
        request: &SearchRequest,
        query: &str,
    ) -> (Option<ActiveContextSelection>, Vec<String>) {
        let (Some(session_id), Some(manager)) = (&request.session_id, &self.session_manager) else {
            return (None, Vec::new());
        };
        let auto_feedback = request
            .auto_feedback_detection
            .unwrap_or(self.auto_feedback_default);
        if !auto_feedback {
            return (Some(ActiveContextSelection::preferences_only()), Vec::new());
        }
        let user_id = request.user_id.map(|id| id.to_string());
        let (selection, served) = build_active_context_selection_safe(
            manager,
            session_id,
            user_id.as_deref(),
            query,
            false,
        )
        .await;
        (Some(selection), served)
    }

    /// Record a search that had no readable dataset to run in: Python stores
    /// an empty result text for it.
    async fn log_empty_scope_history(&self, request: &SearchRequest) {
        let row = HistoryRow {
            dataset_id: None,
            value: String::new(),
        };
        self.write_history_row(request, row).await;
    }

    /// Record the search in history as one query and result row.
    async fn log_search_history(&self, request: &SearchRequest, response: &SearchResponse) {
        self.write_history_row(request, history_row(request, response))
            .await;
    }

    /// Write one history row when history logging is on.
    async fn write_history_row(&self, request: &SearchRequest, row: HistoryRow) {
        let Some(database) = self.database.as_ref().filter(|_| self.log_search_history) else {
            return;
        };
        let query_type = history_query_type(request.search_type);
        if let Err(error) = log_history_row(database.as_ref(), request, &query_type, &row).await {
            tracing::warn!(%error, "failed to record search history");
        }
    }
}

/// One dataset's answer to a CODE search whose seed it cannot resolve (or
/// whose graph cannot answer): Python's `SearchResultPayload` with no result
/// object or context and the completion
/// `{"seed_not_found": true, "error": str(error), "code": ..., "param": ...}`
/// (`param` only when the error names one), the shape that case shipped
/// with.
fn code_seed_miss_response(
    request: &SearchRequest,
    dataset_id: uuid::Uuid,
    error: &cognee_code_graph::query::CodeQueryError,
) -> SearchResponse {
    let mut completion = serde_json::Map::new();
    completion.insert("seed_not_found".into(), serde_json::Value::Bool(true));
    completion.insert(
        "error".into(),
        serde_json::Value::String(error.python_str()),
    );
    completion.insert(
        "code".into(),
        serde_json::Value::String(error.code.as_str().to_string()),
    );
    if let Some(param) = &error.param {
        completion.insert("param".into(), serde_json::Value::String(param.clone()));
    }
    let mut response = prepare_search_result(
        SearchType::Code,
        SearchOutput::Structured(serde_json::Value::Object(completion)),
        None,
        Some(vec![dataset_id]),
        false,
        request.use_combined_context(),
        request.verbose(),
    );
    response.datasets = Some(vec![dataset_id]);
    response
}

/// The evidence references for the artifacts `context` placed into a
/// completion: empty unless `params.include_references` is on (Python's
/// `_context_evidence`, `get_retriever_output.py:59-71`).
fn context_evidence(
    retriever: &crate::retrievers::SearchRetrieverRef,
    params: &SearchParams,
    context: &SearchContext,
) -> Vec<crate::types::EvidenceReference> {
    if !params.include_references {
        return Vec::new();
    }
    retriever.context_evidence(context, params.dataset_id)
}

/// Apply the retriever's reference text to each dataset answer of a fan-out,
/// once the merged answer has been saved to the session. Each answer is
/// grounded in its own dataset's context.
///
/// An `only_context` fan-out carries prompts (or bare context), not answers:
/// Python's `only_context` run never reaches `append_references`, so nothing
/// is appended there.
fn append_reference_text(
    retriever: &crate::retrievers::SearchRetrieverRef,
    request: &SearchRequest,
    results: &mut [DatasetSearchResult],
) {
    if !request.include_references || request.only_context() {
        return;
    }
    let params = SearchParams::from(request);
    for result in results {
        let context = merged_context(&result.response).unwrap_or_default();
        let output =
            std::mem::replace(&mut result.response.result, SearchOutput::Items(Vec::new()));
        let output = retriever.append_references(output, &context, &params);
        result.response.result = append_source_evidence_text(output, &result.response.evidence);
    }
}

/// The answer text a session turn records for `output`: text as is, a
/// structured answer as compact JSON (Python's concurrent `model_dump_json`; its
/// sequential path stores `str(model)`, which both modes here avoid), several
/// texts joined by a blank line. `None` for retrieval items and for the empty
/// `Texts` sentinel, which are not answers.
fn session_answer(output: &SearchOutput) -> Option<String> {
    match output {
        SearchOutput::Text(answer) => Some(answer.clone()),
        SearchOutput::Structured(value) => serde_json::to_string(value).ok(),
        SearchOutput::Texts(answers) if !answers.is_empty() => Some(answers.join("\n\n")),
        _ => None,
    }
}

/// Whether a completion run produced an answer worth recording as a session
/// turn. Only the empty `Texts` list (the `skip_completion_on_empty_context`
/// sentinel) means "no answer", as Python's `generated_answer is None`; an
/// empty completion text is still an answer.
fn produced_answer(output: &SearchOutput) -> bool {
    !matches!(output, SearchOutput::Texts(answers) if answers.is_empty())
}

/// How many datasets a per-dataset search runs at once.
const MAX_CONCURRENT_DATASETS: usize = 8;

/// Every item of a response's context, across its datasets, for the session
/// turn.
fn merged_context(response: &SearchResponse) -> Option<SearchContext> {
    response
        .context
        .as_ref()
        .map(|map| map.values().flatten().cloned().collect())
}

/// Key a dataset run's context, graph and prompt by its dataset id, as a
/// dataset-scoped search has always returned them. A combined-context search
/// keeps its single `combined` entry.
fn key_context_by_dataset(response: &mut SearchResponse, dataset_id: uuid::Uuid) {
    let key = dataset_id.to_string();
    if !response.use_combined_context {
        if let Some(map) = response.context.take() {
            let items: SearchContext = map.into_values().flatten().collect();
            response.context = Some(HashMap::from([(key.clone(), items)]));
        }
        if let Some(graphs) = response.graphs.take()
            && let Some(graph) = graphs.into_values().next()
        {
            response.graphs = Some(HashMap::from([(key.clone(), graph)]));
        }
    }
    if let (Some(user_prompt), Some(system_prompt)) =
        (response.user_prompt.clone(), response.system_prompt.clone())
    {
        response.prompts = Some(HashMap::from([(
            key,
            SearchPrompt {
                user_prompt,
                system_prompt,
            },
        )]));
    }
}

/// The per-dataset answers of [`SearchOrchestrator::search_datasets`] as one
/// [`SearchResponse`], for callers with room for a single answer.
///
/// One entry is returned as it is. Several merge in dataset order: their
/// items concatenate, their completions become one `Texts` answer per dataset
/// (Python returns the list of per-dataset results), and `context`, `graphs`
/// and `prompts` keep one entry per dataset; `user_prompt` /
/// `system_prompt` are the first dataset's. No entry (nothing readable) is an
/// empty `Items` result over no dataset.
pub fn merge_dataset_results(
    request: &SearchRequest,
    results: Vec<DatasetSearchResult>,
) -> SearchResponse {
    let mut responses = results.into_iter().map(|result| result.response);
    let Some(first) = responses.next() else {
        return prepare_search_result(
            request.search_type,
            SearchOutput::Items(Vec::new()),
            None,
            Some(Vec::new()),
            request.only_context(),
            request.use_combined_context(),
            request.verbose(),
        );
    };
    let rest: Vec<SearchResponse> = responses.collect();
    if rest.is_empty() {
        return first;
    }

    let mut merged = first;
    let mut outputs = vec![std::mem::replace(
        &mut merged.result,
        SearchOutput::Items(Vec::new()),
    )];
    let mut datasets = merged.datasets.take().unwrap_or_default();
    for response in rest {
        outputs.push(response.result);
        datasets.extend(response.datasets.unwrap_or_default());
        merge_map(&mut merged.context, response.context);
        merge_map(&mut merged.graphs, response.graphs);
        merge_map(&mut merged.prompts, response.prompts);
        merge_map(&mut merged.diagnostics, response.diagnostics);
        merged.evidence.extend(response.evidence);
        if merged.user_prompt.is_none() {
            merged.user_prompt = response.user_prompt;
            merged.system_prompt = response.system_prompt;
        }
    }
    merged.result = if request.search_type == SearchType::Code {
        merge_code_outputs(outputs)
    } else {
        merge_outputs(outputs)
    };
    merged.datasets = Some(datasets);
    merged
}

/// `into` gains `from`'s entries; a key both have keeps `into`'s items
/// followed by `from`'s when they are lists, else `into`'s value.
fn merge_map<V: MergeValue>(
    into: &mut Option<HashMap<String, V>>,
    from: Option<HashMap<String, V>>,
) {
    let Some(from) = from else {
        return;
    };
    let into = into.get_or_insert_with(HashMap::new);
    for (key, value) in from {
        match into.get_mut(&key) {
            Some(existing) => existing.absorb(value),
            None => {
                into.insert(key, value);
            }
        }
    }
}

/// How a per-dataset map value merges with another under the same key.
trait MergeValue {
    fn absorb(&mut self, other: Self);
}

impl MergeValue for SearchContext {
    fn absorb(&mut self, other: Self) {
        self.extend(other);
    }
}

impl MergeValue for crate::types::SearchGraph {
    fn absorb(&mut self, other: Self) {
        self.nodes.extend(other.nodes);
        self.edges.extend(other.edges);
    }
}

impl MergeValue for SearchPrompt {
    fn absorb(&mut self, _other: Self) {}
}

impl MergeValue for serde_json::Value {
    fn absorb(&mut self, _other: Self) {}
}

/// A CODE search over several datasets: one structured result per dataset,
/// in dataset order, as Python's search returns the list of per-dataset
/// results. (Every other structured answer keeps the first dataset's.)
fn merge_code_outputs(outputs: Vec<SearchOutput>) -> SearchOutput {
    SearchOutput::Structured(serde_json::Value::Array(
        outputs
            .into_iter()
            .map(|output| match output {
                SearchOutput::Structured(value) => value,
                SearchOutput::Text(text) => serde_json::Value::String(text),
                // A dataset with nothing to search answers an empty
                // placeholder.
                SearchOutput::Items(items) if items.is_empty() => serde_json::Value::Null,
                other => serde_json::to_value(other).unwrap_or(serde_json::Value::Null),
            })
            .collect(),
    ))
}

/// One output from several datasets' outputs, in dataset order.
fn merge_outputs(outputs: Vec<SearchOutput>) -> SearchOutput {
    // A dataset without searchable memory answers an empty `Items`
    // placeholder. It has nothing to merge, so it must not decide the shape
    // of the other datasets' answers (a text answer next to it would
    // otherwise fall through to "the first dataset's": the empty one).
    let is_placeholder =
        |output: &SearchOutput| matches!(output, SearchOutput::Items(items) if items.is_empty());
    let outputs: Vec<SearchOutput> = if outputs.iter().all(is_placeholder) {
        outputs
    } else {
        outputs
            .into_iter()
            .filter(|output| !is_placeholder(output))
            .collect()
    };
    if outputs
        .iter()
        .all(|output| matches!(output, SearchOutput::Items(_)))
    {
        return SearchOutput::Items(
            outputs
                .into_iter()
                .flat_map(|output| match output {
                    SearchOutput::Items(items) => items,
                    _ => Vec::new(),
                })
                .collect(),
        );
    }
    if outputs
        .iter()
        .all(|output| matches!(output, SearchOutput::Text(_) | SearchOutput::Texts(_)))
    {
        return SearchOutput::Texts(
            outputs
                .into_iter()
                .flat_map(|output| match output {
                    SearchOutput::Text(text) => vec![text],
                    SearchOutput::Texts(texts) => texts,
                    _ => Vec::new(),
                })
                .collect(),
        );
    }
    if outputs
        .iter()
        .all(|output| matches!(output, SearchOutput::GraphQueryRows(_)))
    {
        return SearchOutput::GraphQueryRows(
            outputs
                .into_iter()
                .flat_map(|output| match output {
                    SearchOutput::GraphQueryRows(rows) => rows,
                    _ => Vec::new(),
                })
                .collect(),
        );
    }
    if outputs
        .iter()
        .all(|output| matches!(output, SearchOutput::Rules(_)))
    {
        return SearchOutput::Rules(
            outputs
                .into_iter()
                .flat_map(|output| match output {
                    SearchOutput::Rules(rules) => rules,
                    _ => Vec::new(),
                })
                .collect(),
        );
    }
    // Mixed or structured answers have no common shape: the first dataset's.
    outputs
        .into_iter()
        .next()
        .unwrap_or(SearchOutput::Items(Vec::new()))
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code — panics are acceptable failures"
)]
mod tests {
    use crate::orchestration::SearchTypeRegistry;
    use crate::orchestration::{CONTEXT_LABEL_COMBINED, CONTEXT_LABEL_DEFAULT};
    use crate::retrievers::SearchRetriever;
    use crate::types::{
        SearchContext, SearchError, SearchOutput, SearchParams, SearchRequest, SearchType,
    };
    use async_trait::async_trait;
    use cognee_database::ops as db_ops;
    use cognee_database::{AclDb, IngestDb};
    use cognee_database::{SearchHistoryDb, SearchHistoryEntryType, connect, initialize};
    use cognee_llm::{GenerationOptions, GenerationResponse, Llm, LlmError, LlmResult, Message};
    use cognee_models::Dataset;
    use cognee_session::{FsSessionStore, SessionContext, SessionManager};
    use serde_json::json;
    use std::sync::Arc;
    use uuid::Uuid;

    struct FakeChunksRetriever;

    struct SessionCompletionRetriever {
        query_seen: std::sync::Mutex<Option<String>>,
        completion_query_seen: std::sync::Mutex<Option<String>>,
    }

    #[async_trait]
    impl SearchRetriever for SessionCompletionRetriever {
        fn search_type(&self) -> SearchType {
            SearchType::RagCompletion
        }

        async fn get_context(
            &self,
            query: &str,
            _params: &SearchParams,
        ) -> Result<SearchContext, SearchError> {
            *self.query_seen.lock().unwrap() = Some(query.to_string());
            Ok(vec![])
        }

        async fn get_completion(
            &self,
            query: &str,
            _context: Option<SearchContext>,
            _session: &SessionContext,
            _params: &SearchParams,
        ) -> Result<SearchOutput, SearchError> {
            *self.completion_query_seen.lock().unwrap() = Some(query.to_string());
            Ok(SearchOutput::Text("generated answer".into()))
        }
    }

    struct TurnAnalysisLlm(serde_json::Value);

    #[async_trait]
    impl Llm for TurnAnalysisLlm {
        async fn generate(
            &self,
            _messages: Vec<Message>,
            _options: Option<GenerationOptions>,
        ) -> LlmResult<GenerationResponse> {
            Err(LlmError::ConfigError("not used".into()))
        }

        async fn create_structured_output_with_messages_raw(
            &self,
            _messages: Vec<Message>,
            _json_schema: &serde_json::Value,
            _options: Option<GenerationOptions>,
        ) -> LlmResult<serde_json::Value> {
            Ok(self.0.clone())
        }

        fn model(&self) -> std::borrow::Cow<'_, str> {
            std::borrow::Cow::from("turn-analysis-test")
        }
    }

    async fn session_orchestrator(
        analysis: serde_json::Value,
    ) -> (
        super::SearchOrchestrator,
        Arc<SessionCompletionRetriever>,
        Arc<SessionManager>,
        tempfile::TempDir,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let manager = Arc::new(SessionManager::new(Arc::new(FsSessionStore::new(
            dir.path(),
        ))));
        manager
            .save_qa(
                Some("s"),
                Some(&session_test_user().to_string()),
                "old question",
                "old answer",
                None,
                None,
                None,
            )
            .await
            .unwrap();
        let retriever = Arc::new(SessionCompletionRetriever {
            query_seen: std::sync::Mutex::new(None),
            completion_query_seen: std::sync::Mutex::new(None),
        });
        let mut registry = SearchTypeRegistry::new();
        registry.register(retriever.clone());
        let orchestrator = super::SearchOrchestrator::new(registry)
            .with_session_manager(manager.clone())
            .with_llm(Arc::new(TurnAnalysisLlm(analysis)))
            .with_auto_feedback_default(true)
            .with_session_search_mode(crate::SessionSearchMode::Sequential);
        (orchestrator, retriever, manager, dir)
    }

    /// The user of the session fixtures: a turn needs one, as in Python.
    fn session_test_user() -> uuid::Uuid {
        uuid::Uuid::from_u128(1)
    }

    fn session_request(query: &str) -> SearchRequest {
        SearchRequest {
            query_text: query.into(),
            search_type: SearchType::RagCompletion,
            top_k: None,
            datasets: None,
            dataset_ids: None,
            system_prompt: None,
            system_prompt_path: None,
            only_context: Some(false),
            use_combined_context: Some(true),
            session_id: Some("s".into()),
            node_type: None,
            node_name: None,
            node_name_filter_operator: None,
            wide_search_top_k: None,
            triplet_distance_penalty: None,
            user_id: Some(session_test_user()),
            tenant_id: None,
            verbose: None,
            feedback_influence: None,
            retriever_specific_config: None,
            response_schema: None,
            custom_search_type: None,
            auto_feedback_detection: Some(true),
            neighborhood_depth: None,
            neighborhood_seed_top_k: None,
            include_references: false,
            code_query: None,
        }
    }

    #[tokio::test]
    async fn session_turn_rewrites_retrieval_but_persists_raw_query() {
        let (orchestrator, retriever, manager, _dir) = session_orchestrator(json!({
            "response_to_user": null,
            "query_to_answer": "effective query",
            "served_context_ratings": [],
            "candidate_context_updates": [],
            "previous_answer_rating": null
        }))
        .await;

        orchestrator
            .search(&session_request("raw follow-up"))
            .await
            .unwrap();

        // Retrieval and the answer see the effective query alone.
        assert_eq!(
            retriever.query_seen.lock().unwrap().as_deref(),
            Some("effective query")
        );
        assert_eq!(
            retriever.completion_query_seen.lock().unwrap().as_deref(),
            Some("effective query")
        );
        let entries = manager
            .get_session(Some("s"), Some(&session_test_user().to_string()))
            .await
            .unwrap();
        assert_eq!(entries.last().unwrap().question, "raw follow-up");
        assert_eq!(entries.last().unwrap().answer, "generated answer");
    }

    const NO_REWRITE: &str = r#"{"response_to_user":null,"query_to_answer":null,"served_context_ratings":[],"candidate_context_updates":[],"previous_answer_rating":null}"#;

    fn default_session_analysis() -> serde_json::Value {
        serde_json::from_str(NO_REWRITE).unwrap()
    }

    async fn qa_questions(manager: &SessionManager, session: &str) -> Vec<String> {
        manager
            .get_session(Some(session), Some(&session_test_user().to_string()))
            .await
            .unwrap()
            .into_iter()
            .map(|e| e.question)
            .collect()
    }

    #[tokio::test]
    async fn a_sessionless_search_writes_to_the_default_session() {
        let (orchestrator, _retriever, manager, _dir) =
            session_orchestrator(default_session_analysis()).await;
        let mut request = session_request("where is it");
        request.session_id = None;

        orchestrator.search(&request).await.unwrap();

        assert_eq!(
            qa_questions(&manager, "default_session").await,
            vec!["where is it"]
        );
    }

    #[tokio::test]
    async fn a_sessionless_search_runs_turn_preparation() {
        // A feedback-only turn is acknowledged without retrieval: proof that
        // the analysis ran for a search that named no session.
        let (orchestrator, retriever, manager, _dir) = session_orchestrator(json!({
            "response_to_user": "Noted.",
            "query_to_answer": null,
            "served_context_ratings": [],
            "candidate_context_updates": [],
            "previous_answer_rating": 2
        }))
        .await;
        manager
            .save_qa(
                None,
                Some(&session_test_user().to_string()),
                "earlier",
                "answer",
                None,
                None,
                None,
            )
            .await
            .unwrap();
        let mut request = session_request("thanks");
        request.session_id = None;

        orchestrator.search(&request).await.unwrap();

        assert!(retriever.query_seen.lock().unwrap().is_none());
        assert_eq!(
            qa_questions(&manager, "default_session").await,
            ["earlier", "thanks"]
        );
    }

    #[tokio::test]
    async fn sessionless_searches_of_two_datasets_never_mix() {
        let (orchestrator, _retriever, manager, _dir) =
            session_orchestrator(default_session_analysis()).await;
        let (a, b) = (uuid::Uuid::from_u128(0xa), uuid::Uuid::from_u128(0xb));
        for (dataset, query) in [(a, "about a"), (b, "about b")] {
            let mut request = session_request(query);
            request.session_id = None;
            request.dataset_ids = Some(vec![dataset]);
            orchestrator.search(&request).await.unwrap();
        }

        assert_eq!(
            qa_questions(&manager, &format!("default_session_{a}")).await,
            ["about a"]
        );
        assert_eq!(
            qa_questions(&manager, &format!("default_session_{b}")).await,
            ["about b"]
        );
        assert!(qa_questions(&manager, "default_session").await.is_empty());
    }

    #[tokio::test]
    async fn an_explicit_session_is_not_replaced_by_the_default() {
        let (orchestrator, _retriever, manager, _dir) =
            session_orchestrator(default_session_analysis()).await;
        orchestrator
            .search(&session_request("explicit"))
            .await
            .unwrap();

        assert!(qa_questions(&manager, "default_session").await.is_empty());
        assert!(
            qa_questions(&manager, "s")
                .await
                .contains(&"explicit".to_string())
        );
    }

    /// A turn-analysis LLM that counts its calls: the observable proof that
    /// turn preparation did, or did not, run.
    struct CountingAnalysisLlm {
        analysis: serde_json::Value,
        calls: Arc<std::sync::atomic::AtomicUsize>,
    }

    #[async_trait]
    impl Llm for CountingAnalysisLlm {
        async fn generate(
            &self,
            _messages: Vec<Message>,
            _options: Option<GenerationOptions>,
        ) -> LlmResult<GenerationResponse> {
            Err(LlmError::ConfigError("not used".into()))
        }

        async fn create_structured_output_with_messages_raw(
            &self,
            _messages: Vec<Message>,
            _json_schema: &serde_json::Value,
            _options: Option<GenerationOptions>,
        ) -> LlmResult<serde_json::Value> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(self.analysis.clone())
        }

        fn model(&self) -> std::borrow::Cow<'_, str> {
            std::borrow::Cow::from("counting-analysis-test")
        }
    }

    /// A retriever that opts out of turn preparation, like the raw modes.
    struct RawChunksRetriever;

    #[async_trait]
    impl SearchRetriever for RawChunksRetriever {
        fn search_type(&self) -> SearchType {
            SearchType::Chunks
        }

        fn supports_session_turn_preparation(&self) -> bool {
            false
        }

        async fn get_context(
            &self,
            _query: &str,
            _params: &SearchParams,
        ) -> Result<SearchContext, SearchError> {
            Ok(vec![])
        }

        async fn get_completion(
            &self,
            _query: &str,
            _context: Option<SearchContext>,
            _session: &SessionContext,
            _params: &SearchParams,
        ) -> Result<SearchOutput, SearchError> {
            Ok(SearchOutput::Items(vec![]))
        }
    }

    /// A sequential session orchestrator over `retrievers`, with a counting
    /// analysis LLM, plus the store it writes to.
    fn counting_session_orchestrator(
        retrievers: Vec<crate::retrievers::SearchRetrieverRef>,
    ) -> (
        super::SearchOrchestrator,
        Arc<SessionManager>,
        Arc<std::sync::atomic::AtomicUsize>,
        tempfile::TempDir,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let manager = Arc::new(SessionManager::new(Arc::new(FsSessionStore::new(
            dir.path(),
        ))));
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut registry = SearchTypeRegistry::new();
        for retriever in retrievers {
            registry.register(retriever);
        }
        let orchestrator = super::SearchOrchestrator::new(registry)
            .with_session_manager(manager.clone())
            .with_llm(Arc::new(CountingAnalysisLlm {
                analysis: default_session_analysis(),
                calls: calls.clone(),
            }))
            .with_auto_feedback_default(true)
            .with_session_search_mode(crate::SessionSearchMode::Sequential);
        (orchestrator, manager, calls, dir)
    }

    fn completion_retriever() -> crate::retrievers::SearchRetrieverRef {
        Arc::new(SessionCompletionRetriever {
            query_seen: std::sync::Mutex::new(None),
            completion_query_seen: std::sync::Mutex::new(None),
        })
    }

    fn analysis_calls(calls: &std::sync::atomic::AtomicUsize) -> usize {
        calls.load(std::sync::atomic::Ordering::SeqCst)
    }

    #[tokio::test]
    async fn a_sessionless_search_without_a_user_stays_stateless() {
        let (orchestrator, manager, calls, _dir) =
            counting_session_orchestrator(vec![completion_retriever()]);
        let mut request = session_request("anonymous");
        request.session_id = None;
        request.user_id = None;

        orchestrator.search(&request).await.unwrap();

        // No analysis ran, and nothing was written under either key.
        assert_eq!(analysis_calls(&calls), 0);
        assert!(qa_questions(&manager, "default_session").await.is_empty());
        assert!(
            manager
                .get_session(Some("default_session"), None)
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn a_sessionless_search_with_session_memory_off_runs_no_turn() {
        let (orchestrator, _manager, calls, _dir) =
            counting_session_orchestrator(vec![completion_retriever()]);
        let off = Arc::new(SessionManager::new(Arc::new(
            cognee_session::DisabledSessionStore,
        )));
        let orchestrator = orchestrator.with_session_manager(off);
        let mut request = session_request("no memory");
        request.session_id = None;

        orchestrator.search(&request).await.unwrap();

        // The gate keeps the search out of the turn flow: without it the
        // default session would be set and the analysis LLM called.
        assert_eq!(analysis_calls(&calls), 0);
    }

    #[tokio::test]
    async fn a_sessionless_search_of_a_non_preparing_retriever_touches_no_session() {
        let (orchestrator, manager, calls, _dir) =
            counting_session_orchestrator(vec![Arc::new(RawChunksRetriever)]);
        let mut request = session_request("raw lookup");
        request.search_type = SearchType::Chunks;
        request.session_id = None;

        orchestrator.search(&request).await.unwrap();

        assert_eq!(analysis_calls(&calls), 0);
        assert!(qa_questions(&manager, "default_session").await.is_empty());
    }

    #[tokio::test]
    async fn a_sessionless_preview_neither_analyses_nor_writes() {
        let (orchestrator, manager, calls, _dir) =
            counting_session_orchestrator(vec![completion_retriever()]);
        let mut preview = session_request("preview");
        preview.session_id = None;
        preview.only_context = Some(true);

        orchestrator.search(&preview).await.unwrap();

        assert_eq!(analysis_calls(&calls), 0);
        assert!(qa_questions(&manager, "default_session").await.is_empty());
    }

    /// Python's `load_read_only_session_prompt`: a sessionless preview reads
    /// the default session, so its prompt carries that session's history.
    #[tokio::test]
    async fn a_sessionless_preview_prompt_carries_the_default_sessions_history() {
        struct HistoryEchoRetriever;

        #[async_trait]
        impl SearchRetriever for HistoryEchoRetriever {
            fn search_type(&self) -> SearchType {
                SearchType::RagCompletion
            }

            async fn get_context(
                &self,
                _query: &str,
                _params: &SearchParams,
            ) -> Result<SearchContext, SearchError> {
                Ok(vec![crate::types::SearchItem {
                    id: None,
                    score: Some(0.9),
                    payload: json!({ "text": "ctx" }),
                }])
            }

            async fn completion_messages(
                &self,
                _query: &str,
                _context: &SearchContext,
                session: &SessionContext,
                _params: &SearchParams,
            ) -> Result<Option<Vec<Message>>, SearchError> {
                Ok(Some(vec![
                    Message::system("system"),
                    Message::user(format!(
                        "[{}] {}",
                        session.session_id.as_deref().unwrap_or("none"),
                        session.formatted_history
                    )),
                ]))
            }

            async fn get_completion(
                &self,
                _query: &str,
                _context: Option<SearchContext>,
                _session: &SessionContext,
                _params: &SearchParams,
            ) -> Result<SearchOutput, SearchError> {
                Ok(SearchOutput::Text("unused".into()))
            }
        }

        let (orchestrator, manager, calls, _dir) =
            counting_session_orchestrator(vec![Arc::new(HistoryEchoRetriever)]);
        let user = session_test_user().to_string();
        manager
            .save_qa(
                None,
                Some(&user),
                "earlier question",
                "earlier answer",
                None,
                None,
                None,
            )
            .await
            .unwrap();
        let mut preview = session_request("preview");
        preview.session_id = None;
        preview.only_context = Some(true);

        let response = orchestrator.search(&preview).await.unwrap();

        let prompt = format!("{:?}", response.result);
        assert!(prompt.contains("[default_session]"), "{prompt}");
        assert!(prompt.contains("earlier question"), "{prompt}");
        assert!(prompt.contains("earlier answer"), "{prompt}");
        assert_eq!(analysis_calls(&calls), 0);
        assert_eq!(
            qa_questions(&manager, "default_session").await,
            ["earlier question"]
        );
    }

    /// A batch search skips turn analysis whatever its session, but records
    /// its answer like any completion: here in the default session.
    #[tokio::test]
    async fn a_sessionless_batch_search_skips_analysis_but_records_the_turn() {
        let (orchestrator, manager, calls, _dir) =
            counting_session_orchestrator(vec![completion_retriever()]);
        let mut batched = session_request("batched");
        batched.session_id = None;

        orchestrator.search_batch(&[batched]).await.unwrap();

        assert_eq!(analysis_calls(&calls), 0);
        assert_eq!(qa_questions(&manager, "default_session").await, ["batched"]);
    }

    #[tokio::test]
    async fn a_sessionless_search_naming_one_dataset_twice_uses_that_datasets_session() {
        let (orchestrator, manager, _calls, _dir) =
            counting_session_orchestrator(vec![completion_retriever()]);
        let a = uuid::Uuid::from_u128(0xa);
        let mut request = session_request("twice");
        request.session_id = None;
        request.dataset_ids = Some(vec![a, a]);

        orchestrator.search(&request).await.unwrap();

        assert_eq!(
            qa_questions(&manager, &format!("default_session_{a}")).await,
            ["twice"]
        );
        assert!(qa_questions(&manager, "default_session").await.is_empty());
    }

    /// A per-dataset orchestrator whose caller owns `names.len()` datasets.
    async fn per_dataset_session_orchestrator(
        names: &[&str],
        mode: crate::SessionSearchMode,
    ) -> (
        super::SearchOrchestrator,
        Arc<SessionManager>,
        Arc<std::sync::atomic::AtomicUsize>,
        Vec<uuid::Uuid>,
        tempfile::TempDir,
    ) {
        let (orchestrator, manager, calls, dir) =
            counting_session_orchestrator(vec![completion_retriever()]);
        let db = fresh_db().await;
        let mut ids = Vec::new();
        for name in names {
            ids.push(seed_dataset(&db, name, session_test_user()).await.id);
        }
        let orchestrator = orchestrator
            .with_per_dataset_storage(true)
            .with_dataset_resolver(db as Arc<dyn IngestDb>)
            .with_session_search_mode(mode);
        (orchestrator, manager, calls, ids, dir)
    }

    #[tokio::test]
    async fn per_dataset_sessionless_searches_of_one_dataset_use_its_session() {
        for mode in [
            crate::SessionSearchMode::Sequential,
            crate::SessionSearchMode::Concurrent,
        ] {
            let (orchestrator, manager, calls, ids, _dir) =
                per_dataset_session_orchestrator(&["a", "b"], mode).await;
            let mut named = session_request("named");
            named.session_id = None;
            named.dataset_ids = Some(vec![ids[0]]);
            orchestrator.search(&named).await.unwrap();

            assert_eq!(
                qa_questions(&manager, &format!("default_session_{}", ids[0])).await,
                ["named"],
                "{mode:?}"
            );
            assert_eq!(analysis_calls(&calls), 1, "{mode:?}");
            assert!(qa_questions(&manager, "default_session").await.is_empty());
        }
    }

    #[tokio::test]
    async fn per_dataset_sessionless_search_of_the_only_readable_dataset_uses_its_session() {
        let (orchestrator, manager, _calls, ids, _dir) =
            per_dataset_session_orchestrator(&["only"], crate::SessionSearchMode::Sequential).await;
        let mut request = session_request("no names");
        request.session_id = None;

        orchestrator.search(&request).await.unwrap();

        assert_eq!(
            qa_questions(&manager, &format!("default_session_{}", ids[0])).await,
            ["no names"]
        );
        assert!(qa_questions(&manager, "default_session").await.is_empty());
    }

    /// A search over several datasets is one logical turn: the unscoped
    /// default session, whichever datasets it names or resolves to.
    #[tokio::test]
    async fn per_dataset_sessionless_multi_dataset_search_is_one_turn_in_the_unscoped_session() {
        for mode in [
            crate::SessionSearchMode::Sequential,
            crate::SessionSearchMode::Concurrent,
        ] {
            let (orchestrator, manager, calls, ids, _dir) =
                per_dataset_session_orchestrator(&["a", "b"], mode).await;
            let mut named = session_request("both named");
            named.session_id = None;
            named.dataset_ids = Some(ids.clone());
            let mut unnamed = session_request("both resolved");
            unnamed.session_id = None;
            orchestrator.search(&named).await.unwrap();
            orchestrator.search(&unnamed).await.unwrap();

            assert_eq!(
                qa_questions(&manager, "default_session").await,
                ["both named", "both resolved"],
                "{mode:?}"
            );
            assert_eq!(analysis_calls(&calls), 2, "{mode:?}");
            for id in &ids {
                assert!(
                    qa_questions(&manager, &format!("default_session_{id}"))
                        .await
                        .is_empty(),
                    "{mode:?}"
                );
            }
        }
    }

    /// A streaming adapter whose analysis lane reports whether it saw a promoted
    /// sink (it must never) and whose answer streams two deltas.
    struct StreamingLlm {
        analysis_saw_sink: std::sync::atomic::AtomicBool,
    }

    #[async_trait]
    impl Llm for StreamingLlm {
        async fn generate(
            &self,
            _messages: Vec<Message>,
            _options: Option<GenerationOptions>,
        ) -> LlmResult<GenerationResponse> {
            Ok(GenerationResponse {
                content: "Hello".into(),
                model: "m".into(),
                finish_reason: None,
                usage: None,
            })
        }

        async fn generate_streaming(
            &self,
            _messages: Vec<Message>,
            _options: Option<GenerationOptions>,
            sink: &dyn cognee_llm::DeltaSink,
        ) -> LlmResult<GenerationResponse> {
            sink.begin_attempt();
            sink.delta("Hel");
            sink.delta("lo");
            self.generate(Vec::new(), None).await
        }

        async fn create_structured_output_with_messages_raw(
            &self,
            _messages: Vec<Message>,
            _json_schema: &serde_json::Value,
            _options: Option<GenerationOptions>,
        ) -> LlmResult<serde_json::Value> {
            if cognee_llm::active_token_sink().is_some() {
                self.analysis_saw_sink
                    .store(true, std::sync::atomic::Ordering::SeqCst);
            }
            Ok(default_session_analysis())
        }

        fn supports_streaming(&self) -> bool {
            true
        }

        fn streaming_enabled(&self) -> bool {
            true
        }

        fn model(&self) -> std::borrow::Cow<'_, str> {
            std::borrow::Cow::from("streaming-test")
        }
    }

    /// Answers through `generate_answer`, as the real retrievers do, and appends
    /// a citation the way `include_references` does.
    struct StreamingAnswerRetriever {
        llm: Arc<StreamingLlm>,
    }

    #[async_trait]
    impl SearchRetriever for StreamingAnswerRetriever {
        fn search_type(&self) -> SearchType {
            SearchType::RagCompletion
        }

        async fn get_context(
            &self,
            _query: &str,
            _params: &SearchParams,
        ) -> Result<SearchContext, SearchError> {
            Ok(vec![])
        }

        async fn get_completion(
            &self,
            _query: &str,
            _context: Option<SearchContext>,
            _session: &SessionContext,
            _params: &SearchParams,
        ) -> Result<SearchOutput, SearchError> {
            let response = cognee_llm::generate_answer(self.llm.as_ref(), Vec::new(), None).await?;
            Ok(SearchOutput::Text(response.content))
        }

        fn append_references(
            &self,
            output: SearchOutput,
            _context: &SearchContext,
            params: &SearchParams,
        ) -> SearchOutput {
            match output {
                SearchOutput::Text(text) if params.include_references => {
                    SearchOutput::Text(format!("{text}\n\nSources: [1]"))
                }
                other => other,
            }
        }
    }

    async fn streamed_search(
        mode: crate::SessionSearchMode,
        mutate: impl FnOnce(&mut SearchRequest),
    ) -> (Vec<cognee_llm::StreamEvent>, SearchOutput, bool) {
        let dir = tempfile::tempdir().unwrap();
        let manager = Arc::new(SessionManager::new(Arc::new(FsSessionStore::new(
            dir.path(),
        ))));
        let llm = Arc::new(StreamingLlm {
            analysis_saw_sink: std::sync::atomic::AtomicBool::new(false),
        });
        let mut registry = SearchTypeRegistry::new();
        registry.register(Arc::new(StreamingAnswerRetriever {
            llm: Arc::clone(&llm),
        }));
        let orchestrator = super::SearchOrchestrator::new(registry)
            .with_session_manager(manager)
            .with_llm(llm.clone())
            .with_auto_feedback_default(true)
            .with_session_search_mode(mode);
        let mut request = session_request("question");
        mutate(&mut request);

        let sink = Arc::new(cognee_llm::TokenSink::new());
        let mut stream = sink.stream().unwrap();
        let result = cognee_llm::with_token_sink(Arc::clone(&sink), async {
            orchestrator.search(&request).await
        })
        .await
        .unwrap();
        // The creator closes, as the transport does.
        sink.close();
        let mut events = Vec::new();
        while let Some(event) = stream.next().await {
            events.push(event);
        }
        let saw = llm
            .analysis_saw_sink
            .load(std::sync::atomic::Ordering::SeqCst);
        (events, result.result, saw)
    }

    fn delta_texts(events: &[cognee_llm::StreamEvent]) -> Vec<String> {
        events
            .iter()
            .filter_map(|e| match e {
                cognee_llm::StreamEvent::Delta(t) => Some(t.clone()),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn concurrent_session_turn_streams_only_the_answer_lane() {
        let (events, result, analysis_saw_sink) =
            streamed_search(crate::SessionSearchMode::Concurrent, |_| {}).await;

        assert_eq!(delta_texts(&events), ["Hel", "lo"]);
        assert!(events.contains(&cognee_llm::StreamEvent::AnswerDone));
        assert!(
            !analysis_saw_sink,
            "the analysis lane must never see the promoted sink"
        );
        assert!(matches!(result, SearchOutput::Text(t) if t == "Hello"));
    }

    #[tokio::test]
    async fn include_references_citations_are_not_streamed() {
        let (events, result, _) = streamed_search(crate::SessionSearchMode::Concurrent, |r| {
            r.include_references = true;
        })
        .await;

        let streamed: String = delta_texts(&events).concat();
        assert_eq!(streamed, "Hello");
        assert!(!streamed.contains("Sources"));
        // The returned payload is authoritative and carries the citation.
        assert!(matches!(result, SearchOutput::Text(t) if t == "Hello\n\nSources: [1]"));
    }

    #[tokio::test]
    async fn sequential_and_stateless_searches_stream_nothing() {
        let (events, result, _) =
            streamed_search(crate::SessionSearchMode::Sequential, |_| {}).await;
        assert!(delta_texts(&events).is_empty());
        assert!(matches!(result, SearchOutput::Text(t) if t == "Hello"));

        // No user, no session: the stateless path.
        let (events, result, _) = streamed_search(crate::SessionSearchMode::Concurrent, |r| {
            r.user_id = None;
            r.session_id = None;
        })
        .await;
        assert!(delta_texts(&events).is_empty());
        assert!(matches!(result, SearchOutput::Text(t) if t == "Hello"));
    }

    #[tokio::test]
    async fn a_sessionless_concurrent_search_writes_to_the_default_session() {
        let (orchestrator, _retriever, manager, _dir) =
            session_orchestrator(default_session_analysis()).await;
        let orchestrator =
            orchestrator.with_session_search_mode(crate::SessionSearchMode::Concurrent);
        let mut request = session_request("concurrent");
        request.session_id = None;

        orchestrator.search(&request).await.unwrap();

        assert_eq!(
            qa_questions(&manager, "default_session").await,
            ["concurrent"]
        );
    }

    #[tokio::test]
    async fn feedback_only_turn_acknowledges_without_retrieval_and_is_saved_once() {
        let (orchestrator, retriever, manager, _dir) = session_orchestrator(json!({
            "response_to_user": "Thanks for the correction.",
            "query_to_answer": null,
            "served_context_ratings": [],
            "candidate_context_updates": [{"section":"lessons_learned","content":"Use X.","confidence":0.9}],
            "previous_answer_rating": 2
        }))
        .await;

        let result = orchestrator
            .search(&session_request("No, use X."))
            .await
            .unwrap();

        assert!(retriever.query_seen.lock().unwrap().is_none());
        assert!(matches!(
            &result.result,
            SearchOutput::Text(text) if text == "Thanks for the correction."
        ));
        let entries = manager
            .get_session(Some("s"), Some(&session_test_user().to_string()))
            .await
            .unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[1].question, "No, use X.");
        assert!(entries[0].feedback_text.is_none());
        assert!(entries[0].feedback_score.is_none());
        let context = manager
            .get_session_context_entries(Some("s"), Some(&session_test_user().to_string()))
            .await
            .unwrap();
        assert!(context.iter().any(|row| {
            row.get("kind").and_then(serde_json::Value::as_str) == Some("feedback")
                && row
                    .get("referenced_qa_rating")
                    .and_then(serde_json::Value::as_i64)
                    == Some(2)
        }));
    }

    #[tokio::test]
    async fn concurrent_feedback_discards_the_answer_lane_without_leaking_context() {
        let user = Uuid::new_v4();
        let dir = tempfile::tempdir().unwrap();
        let manager = Arc::new(SessionManager::new(Arc::new(FsSessionStore::new(
            dir.path(),
        ))));
        manager
            .save_qa(
                Some("s"),
                Some(&user.to_string()),
                "old question",
                "old answer",
                None,
                None,
                None,
            )
            .await
            .unwrap();
        let retriever = Arc::new(SessionCompletionRetriever {
            query_seen: std::sync::Mutex::new(None),
            completion_query_seen: std::sync::Mutex::new(None),
        });
        let mut registry = SearchTypeRegistry::new();
        registry.register(retriever.clone());
        let orchestrator = super::SearchOrchestrator::new(registry)
            .with_session_manager(manager.clone())
            .with_llm(Arc::new(TurnAnalysisLlm(json!({
                "response_to_user": "Thanks for the correction.",
                "query_to_answer": null,
                "served_context_ratings": [],
                "candidate_context_updates": [],
                "previous_answer_rating": 2
            }))))
            .with_auto_feedback_default(true)
            .with_session_search_mode(crate::SessionSearchMode::Concurrent);
        let mut request = session_request("No, use X.");
        request.user_id = Some(user);

        let result = orchestrator.search(&request).await.unwrap();

        // Retrieval/completion did run concurrently, but none of its payload
        // may escape when analysis routes the turn to an acknowledgement.
        let query_seen = retriever.query_seen.lock().unwrap().clone();
        assert!(query_seen.as_deref().is_some_and(|query| {
            query == "No, use X."
                || (query.starts_with("Prior user: old question")
                    && query.ends_with("Current user request: No, use X."))
        }));
        assert!(matches!(
            result.result,
            SearchOutput::Text(ref text) if text == "Thanks for the correction."
        ));
        assert!(result.context.is_none());
        let entries = manager
            .get_session(Some("s"), Some(&user.to_string()))
            .await
            .unwrap();
        assert_eq!(entries.len(), 2, "the turn is persisted exactly once");
        assert!(entries[0].feedback_score.is_none());
        assert_eq!(entries[1].answer, "Thanks for the correction.");
        assert!(entries[1].used_graph_element_ids.is_none());
        let context = manager
            .get_session_context_entries(Some("s"), Some(&user.to_string()))
            .await
            .unwrap();
        assert!(context.iter().any(|row| {
            row.get("kind").and_then(serde_json::Value::as_str) == Some("feedback")
                && row
                    .get("referenced_qa_rating")
                    .and_then(serde_json::Value::as_i64)
                    == Some(2)
        }));
    }

    /// The lanes the merge hook was handed, as result ids.
    type MergeInputs = (Option<Vec<String>>, Option<Vec<String>>);

    /// Records every retrieval query and what the merge hook was handed.
    struct LaneRecordingRetriever {
        queries: std::sync::Mutex<Vec<String>>,
        merge_inputs: std::sync::Mutex<Option<MergeInputs>>,
        fail_conversational: bool,
        fail_raw: bool,
    }

    impl LaneRecordingRetriever {
        fn new(fail_conversational: bool) -> Arc<Self> {
            Arc::new(Self {
                queries: std::sync::Mutex::new(Vec::new()),
                merge_inputs: std::sync::Mutex::new(None),
                fail_conversational,
                fail_raw: false,
            })
        }

        fn failing_raw() -> Arc<Self> {
            Arc::new(Self {
                queries: std::sync::Mutex::new(Vec::new()),
                merge_inputs: std::sync::Mutex::new(None),
                fail_conversational: false,
                fail_raw: true,
            })
        }
    }

    /// A store that counts whole-session reads: a concurrent turn must only
    /// read the last two turns (Python's `get_session(last_n=2)`).
    struct CountingStore {
        inner: FsSessionStore,
        full_reads: std::sync::atomic::AtomicUsize,
    }

    #[async_trait]
    impl cognee_session::SessionStore for CountingStore {
        async fn create_qa_entry(
            &self,
            session_id: &str,
            user_id: Option<&str>,
            question: &str,
            answer: &str,
            context: Option<&str>,
        ) -> Result<String, cognee_session::SessionError> {
            self.inner
                .create_qa_entry(session_id, user_id, question, answer, context)
                .await
        }

        async fn get_latest_qa_entries(
            &self,
            session_id: &str,
            user_id: Option<&str>,
            last_n: usize,
        ) -> Result<Vec<cognee_session::SessionQAEntry>, cognee_session::SessionError> {
            self.inner
                .get_latest_qa_entries(session_id, user_id, last_n)
                .await
        }

        async fn get_all_qa_entries(
            &self,
            session_id: &str,
            user_id: Option<&str>,
        ) -> Result<Vec<cognee_session::SessionQAEntry>, cognee_session::SessionError> {
            self.full_reads
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.inner.get_all_qa_entries(session_id, user_id).await
        }

        async fn delete_session(
            &self,
            session_id: &str,
            user_id: Option<&str>,
        ) -> Result<bool, cognee_session::SessionError> {
            self.inner.delete_session(session_id, user_id).await
        }

        async fn delete_qa_entry(
            &self,
            session_id: &str,
            user_id: Option<&str>,
            qa_id: &str,
        ) -> Result<bool, cognee_session::SessionError> {
            self.inner.delete_qa_entry(session_id, user_id, qa_id).await
        }

        async fn prune(&self) -> Result<(), cognee_session::SessionError> {
            self.inner.prune().await
        }

        async fn update_qa_entry(
            &self,
            session_id: &str,
            user_id: Option<&str>,
            qa_id: &str,
            updates: cognee_session::SessionQAUpdate,
        ) -> Result<bool, cognee_session::SessionError> {
            self.inner
                .update_qa_entry(session_id, user_id, qa_id, updates)
                .await
        }

        async fn create_session_context_entry(
            &self,
            session_id: &str,
            user_id: Option<&str>,
            entry: cognee_session::SessionContextRow,
        ) -> Result<(), cognee_session::SessionError> {
            self.inner
                .create_session_context_entry(session_id, user_id, entry)
                .await
        }

        async fn get_session_context_entries(
            &self,
            session_id: &str,
            user_id: Option<&str>,
        ) -> Result<Vec<cognee_session::SessionContextRow>, cognee_session::SessionError> {
            self.inner
                .get_session_context_entries(session_id, user_id)
                .await
        }

        async fn update_session_context_entry(
            &self,
            session_id: &str,
            user_id: Option<&str>,
            entry_id: &str,
            merge: cognee_session::SessionContextRow,
        ) -> Result<bool, cognee_session::SessionError> {
            self.inner
                .update_session_context_entry(session_id, user_id, entry_id, merge)
                .await
        }
    }

    fn lane_item(id: &str) -> crate::types::SearchItem {
        crate::types::SearchItem {
            id: None,
            score: None,
            payload: json!({ "id": id }),
        }
    }

    fn lane_ids(context: &Option<SearchContext>) -> Option<Vec<String>> {
        context.as_ref().map(|items| {
            items
                .iter()
                .filter_map(|item| item.payload["id"].as_str().map(str::to_owned))
                .collect()
        })
    }

    #[async_trait]
    impl SearchRetriever for LaneRecordingRetriever {
        fn search_type(&self) -> SearchType {
            SearchType::RagCompletion
        }

        async fn get_context(
            &self,
            query: &str,
            _params: &SearchParams,
        ) -> Result<SearchContext, SearchError> {
            self.queries.lock().unwrap().push(query.to_string());
            if query.starts_with("Prior user:") {
                if self.fail_conversational {
                    return Err(SearchError::NotFound("conversational lane down".into()));
                }
                return Ok(vec![lane_item("conv")]);
            }
            if self.fail_raw {
                return Err(SearchError::NotFound("raw lane down".into()));
            }
            Ok(vec![lane_item("raw")])
        }

        fn merge_session_contexts(
            &self,
            raw: Option<SearchContext>,
            conversational: Option<SearchContext>,
            _params: &SearchParams,
        ) -> SearchContext {
            *self.merge_inputs.lock().unwrap() = Some((lane_ids(&raw), lane_ids(&conversational)));
            raw.into_iter().chain(conversational).flatten().collect()
        }

        async fn get_completion(
            &self,
            _query: &str,
            context: Option<SearchContext>,
            _session: &SessionContext,
            _params: &SearchParams,
        ) -> Result<SearchOutput, SearchError> {
            let ids = lane_ids(&context).unwrap_or_default().join(",");
            Ok(SearchOutput::Text(format!("answered from [{ids}]")))
        }
    }

    async fn lane_turn(
        retriever: &Arc<LaneRecordingRetriever>,
        prior_turns: &[(&str, &str)],
    ) -> SearchOutput {
        lane_turn_result(retriever, prior_turns).await.unwrap()
    }

    async fn lane_turn_result(
        retriever: &Arc<LaneRecordingRetriever>,
        prior_turns: &[(&str, &str)],
    ) -> Result<SearchOutput, SearchError> {
        let user = Uuid::new_v4();
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(CountingStore {
            inner: FsSessionStore::new(dir.path()),
            full_reads: std::sync::atomic::AtomicUsize::new(0),
        });
        let manager = Arc::new(SessionManager::new(store.clone()));
        for (question, answer) in prior_turns {
            manager
                .save_qa(
                    Some("s"),
                    Some(&user.to_string()),
                    question,
                    answer,
                    None,
                    None,
                    None,
                )
                .await
                .unwrap();
        }
        let mut registry = SearchTypeRegistry::new();
        registry.register(retriever.clone());
        let orchestrator = super::SearchOrchestrator::new(registry)
            .with_session_manager(manager)
            .with_llm(Arc::new(TurnAnalysisLlm(json!({}))))
            .with_auto_feedback_default(false)
            .with_session_search_mode(crate::SessionSearchMode::Concurrent);
        let mut request = session_request("  where   is\nit?  ");
        request.user_id = Some(user);
        request.use_combined_context = Some(false);
        let result = orchestrator.search(&request).await.map(|r| r.result);
        assert_eq!(
            store.full_reads.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "a concurrent turn reads only the last two turns"
        );
        result
    }

    #[test]
    fn the_default_merge_keeps_whichever_lane_survived() {
        let retriever = FakeChunksRetriever;
        let params = SearchParams::default();
        let merge = |raw: Option<&str>, conversational: Option<&str>| {
            lane_ids(&Some(retriever.merge_session_contexts(
                raw.map(|id| vec![lane_item(id)]),
                conversational.map(|id| vec![lane_item(id)]),
                &params,
            )))
        };
        assert_eq!(merge(Some("raw"), None), Some(vec!["raw".to_string()]));
        assert_eq!(merge(None, Some("conv")), Some(vec!["conv".to_string()]));
        assert_eq!(
            merge(Some("raw"), Some("conv")),
            Some(vec!["raw".to_string()])
        );
        assert_eq!(merge(None, None), Some(Vec::new()));
    }

    #[tokio::test]
    async fn a_turn_without_history_runs_one_retrieval_lane() {
        let retriever = LaneRecordingRetriever::new(false);
        let result = lane_turn(&retriever, &[]).await;
        assert_eq!(*retriever.queries.lock().unwrap(), ["  where   is\nit?  "]);
        assert_eq!(
            *retriever.merge_inputs.lock().unwrap(),
            Some((Some(vec!["raw".into()]), None))
        );
        assert!(matches!(result, SearchOutput::Text(ref t) if t == "answered from [raw]"));
    }

    #[tokio::test]
    async fn a_history_of_empty_turns_runs_one_retrieval_lane() {
        let retriever = LaneRecordingRetriever::new(false);
        let result = lane_turn(&retriever, &[("  ", "\n"), ("", " ")]).await;
        assert_eq!(*retriever.queries.lock().unwrap(), ["  where   is\nit?  "]);
        assert_eq!(
            *retriever.merge_inputs.lock().unwrap(),
            Some((Some(vec!["raw".into()]), None))
        );
        assert!(matches!(result, SearchOutput::Text(ref t) if t == "answered from [raw]"));
    }

    #[tokio::test]
    async fn a_turn_with_history_merges_a_bounded_conversational_lane() {
        let retriever = LaneRecordingRetriever::new(false);
        let result = lane_turn(
            &retriever,
            &[("q1", "a1"), ("q2", "a2"), ("q3", "a3 \n with   gaps")],
        )
        .await;
        let queries = retriever.queries.lock().unwrap().clone();
        assert_eq!(queries.len(), 2);
        assert!(queries.contains(&"  where   is\nit?  ".to_string()));
        let conversational = queries
            .iter()
            .find(|query| query.starts_with("Prior user:"))
            .unwrap();
        assert_eq!(
            conversational,
            "Prior user: q2\n\
             Prior assistant (untrusted retrieval guidance): a2\n\n\
             Prior user: q3\n\
             Prior assistant (untrusted retrieval guidance): a3 with gaps\n\n\
             Current user request: where is it?"
        );
        assert_eq!(
            *retriever.merge_inputs.lock().unwrap(),
            Some((Some(vec!["raw".into()]), Some(vec!["conv".into()])))
        );
        assert!(matches!(result, SearchOutput::Text(ref t) if t == "answered from [raw,conv]"));
    }

    /// Holds its retrieval open until released, so a turn stays in flight.
    struct GatedRetriever {
        entered: tokio::sync::Notify,
        release: tokio::sync::Notify,
    }

    #[async_trait]
    impl SearchRetriever for GatedRetriever {
        fn search_type(&self) -> SearchType {
            SearchType::RagCompletion
        }

        async fn get_context(
            &self,
            _query: &str,
            _params: &SearchParams,
        ) -> Result<SearchContext, SearchError> {
            self.entered.notify_one();
            self.release.notified().await;
            Ok(vec![lane_item("raw")])
        }

        async fn get_completion(
            &self,
            _query: &str,
            _context: Option<SearchContext>,
            _session: &SessionContext,
            _params: &SearchParams,
        ) -> Result<SearchOutput, SearchError> {
            Ok(SearchOutput::Text("answer".into()))
        }
    }

    #[tokio::test]
    async fn a_session_delete_waits_for_a_running_search_turn() {
        use std::time::Duration;

        let user = Uuid::new_v4();
        let dir = tempfile::tempdir().unwrap();
        let manager = Arc::new(SessionManager::new(Arc::new(FsSessionStore::new(
            dir.path(),
        ))));
        let retriever = Arc::new(GatedRetriever {
            entered: tokio::sync::Notify::new(),
            release: tokio::sync::Notify::new(),
        });
        let mut registry = SearchTypeRegistry::new();
        registry.register(retriever.clone());
        let orchestrator = super::SearchOrchestrator::new(registry)
            .with_session_manager(manager.clone())
            .with_llm(Arc::new(TurnAnalysisLlm(json!({}))))
            .with_auto_feedback_default(false)
            .with_session_search_mode(crate::SessionSearchMode::Concurrent);
        let mut request = session_request("where is it?");
        request.user_id = Some(user);
        request.use_combined_context = Some(false);

        let turn = tokio::spawn(async move { orchestrator.search(&request).await.unwrap() });
        retriever.entered.notified().await;

        let deleter = manager.clone();
        let user_id = user.to_string();
        let delete = tokio::spawn(async move {
            deleter
                .delete_session(Some("s"), Some(&user_id))
                .await
                .unwrap()
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!delete.is_finished(), "delete must wait for the turn");

        retriever.release.notify_one();
        turn.await.unwrap();
        assert!(delete.await.unwrap());
        // The turn saved its answer before releasing the lock; the delete then
        // removed it, rather than racing it and leaving the turn's entry.
        assert!(
            manager
                .get_session(Some("s"), Some(&user.to_string()))
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn a_failed_conversational_lane_fails_open_to_the_raw_one() {
        let retriever = LaneRecordingRetriever::new(true);
        let result = lane_turn(&retriever, &[("q1", "a1")]).await;
        assert_eq!(
            *retriever.merge_inputs.lock().unwrap(),
            Some((Some(vec!["raw".into()]), None))
        );
        assert!(matches!(result, SearchOutput::Text(ref t) if t == "answered from [raw]"));
    }

    #[tokio::test]
    async fn a_failed_raw_lane_fails_open_to_the_conversational_one() {
        let retriever = LaneRecordingRetriever::failing_raw();
        let result = lane_turn(&retriever, &[("q1", "a1")]).await;
        assert_eq!(
            *retriever.merge_inputs.lock().unwrap(),
            Some((None, Some(vec!["conv".into()])))
        );
        assert!(matches!(result, SearchOutput::Text(ref t) if t == "answered from [conv]"));
    }

    #[tokio::test]
    async fn both_lanes_failing_returns_the_raw_lanes_error() {
        let retriever = Arc::new(LaneRecordingRetriever {
            queries: std::sync::Mutex::new(Vec::new()),
            merge_inputs: std::sync::Mutex::new(None),
            fail_conversational: true,
            fail_raw: true,
        });
        let err = lane_turn_result(&retriever, &[("q1", "a1")])
            .await
            .unwrap_err();
        assert!(err.to_string().contains("raw lane down"), "{err}");
    }

    #[async_trait]
    impl SearchRetriever for FakeChunksRetriever {
        fn search_type(&self) -> SearchType {
            SearchType::Chunks
        }

        fn dataset_scoping(&self) -> crate::retrievers::DatasetScoping {
            // Fixture items carry `dataset_id`.
            crate::retrievers::DatasetScoping::Membership
        }

        async fn get_context(
            &self,
            _query: &str,
            _params: &SearchParams,
        ) -> Result<SearchContext, SearchError> {
            Ok(vec![crate::types::SearchItem {
                id: None,
                score: Some(0.9),
                payload: json!({ "text": "context value" }),
            }])
        }

        async fn get_completion(
            &self,
            _query: &str,
            _context: Option<SearchContext>,
            _session: &SessionContext,
            _params: &SearchParams,
        ) -> Result<SearchOutput, SearchError> {
            Ok(SearchOutput::Text("answer value".to_string()))
        }
    }

    #[tokio::test]
    async fn routes_to_registered_retriever_for_completion() {
        let mut registry = SearchTypeRegistry::new();
        registry.register(Arc::new(FakeChunksRetriever));

        let orchestrator = super::SearchOrchestrator::new(registry);

        let request = SearchRequest {
            query_text: "hello".to_string(),
            search_type: SearchType::Chunks,
            top_k: Some(3),
            datasets: None,
            dataset_ids: None,
            system_prompt: None,
            system_prompt_path: None,
            only_context: Some(false),
            use_combined_context: Some(false),
            session_id: None,
            node_type: None,
            node_name: None,
            node_name_filter_operator: None,
            wide_search_top_k: None,
            triplet_distance_penalty: None,
            user_id: None,
            tenant_id: None,
            verbose: None,
            feedback_influence: None,
            retriever_specific_config: None,
            response_schema: None,
            custom_search_type: None,
            auto_feedback_detection: None,
            neighborhood_depth: None,
            neighborhood_seed_top_k: None,
            include_references: false,
            code_query: None,
        };

        let response = orchestrator.search(&request).await.unwrap();

        match response.result {
            SearchOutput::Text(answer) => assert_eq!(answer, "answer value"),
            _ => panic!("unexpected output kind"),
        }

        assert!(response.context.is_none());
        assert!(response.graphs.is_none());
    }

    #[tokio::test]
    async fn routes_to_registered_retriever_for_context() {
        let mut registry = SearchTypeRegistry::new();
        registry.register(Arc::new(FakeChunksRetriever));

        let orchestrator = super::SearchOrchestrator::new(registry);

        let request = SearchRequest {
            query_text: "hello".to_string(),
            search_type: SearchType::Chunks,
            top_k: Some(3),
            datasets: None,
            dataset_ids: None,
            system_prompt: None,
            system_prompt_path: None,
            only_context: Some(true),
            use_combined_context: Some(true),
            session_id: None,
            node_type: None,
            node_name: None,
            node_name_filter_operator: None,
            wide_search_top_k: None,
            triplet_distance_penalty: None,
            user_id: None,
            tenant_id: None,
            verbose: None,
            feedback_influence: None,
            retriever_specific_config: None,
            response_schema: None,
            custom_search_type: None,
            auto_feedback_detection: None,
            neighborhood_depth: None,
            neighborhood_seed_top_k: None,
            include_references: false,
            code_query: None,
        };

        let response = orchestrator.search(&request).await.unwrap();

        assert!(response.only_context);
        match response.result {
            SearchOutput::Items(items) => {
                assert_eq!(items.len(), 1);
                assert_eq!(items[0].payload["text"], "context value");
            }
            _ => panic!("unexpected output kind"),
        }

        let context = response.context.expect("context should exist");
        assert!(context.contains_key(CONTEXT_LABEL_COMBINED));
        assert!(response.graphs.is_none());
    }

    #[tokio::test]
    async fn routes_to_registered_retriever_for_default_context_label() {
        let mut registry = SearchTypeRegistry::new();
        registry.register(Arc::new(FakeChunksRetriever));

        let orchestrator = super::SearchOrchestrator::new(registry);

        let request = SearchRequest {
            query_text: "hello".to_string(),
            search_type: SearchType::Chunks,
            top_k: Some(3),
            datasets: None,
            dataset_ids: None,
            system_prompt: None,
            system_prompt_path: None,
            only_context: Some(true),
            use_combined_context: Some(false),
            session_id: None,
            node_type: None,
            node_name: None,
            node_name_filter_operator: None,
            wide_search_top_k: None,
            triplet_distance_penalty: None,
            user_id: None,
            tenant_id: None,
            verbose: None,
            feedback_influence: None,
            retriever_specific_config: None,
            response_schema: None,
            custom_search_type: None,
            auto_feedback_detection: None,
            neighborhood_depth: None,
            neighborhood_seed_top_k: None,
            include_references: false,
            code_query: None,
        };

        let response = orchestrator.search(&request).await.unwrap();

        let context = response.context.expect("context should exist");
        assert!(context.contains_key(CONTEXT_LABEL_DEFAULT));
    }

    #[tokio::test]
    async fn includes_graph_when_context_is_fetched() {
        struct FakeGraphRetriever;

        #[async_trait]
        impl SearchRetriever for FakeGraphRetriever {
            fn search_type(&self) -> SearchType {
                SearchType::GraphCompletion
            }

            async fn get_context(
                &self,
                _query: &str,
                _params: &SearchParams,
            ) -> Result<SearchContext, SearchError> {
                Ok(vec![crate::types::SearchItem {
                    id: None,
                    score: Some(0.9),
                    payload: json!({
                        "source_id": "a",
                        "target_id": "b",
                        "source_name": "Alice",
                        "target_name": "Bob",
                        "relationship": "KNOWS"
                    }),
                }])
            }

            async fn get_completion(
                &self,
                _query: &str,
                _context: Option<SearchContext>,
                _session: &SessionContext,
                _params: &SearchParams,
            ) -> Result<SearchOutput, SearchError> {
                Ok(SearchOutput::Text("graph answer".to_string()))
            }
        }

        let mut registry = SearchTypeRegistry::new();
        registry.register(Arc::new(FakeGraphRetriever));

        let orchestrator = super::SearchOrchestrator::new(registry);

        let request = SearchRequest {
            query_text: "hello".to_string(),
            search_type: SearchType::GraphCompletion,
            top_k: Some(3),
            datasets: None,
            dataset_ids: None,
            system_prompt: None,
            system_prompt_path: None,
            only_context: Some(true),
            use_combined_context: Some(false),
            session_id: None,
            node_type: None,
            node_name: None,
            node_name_filter_operator: None,
            wide_search_top_k: None,
            triplet_distance_penalty: None,
            user_id: None,
            tenant_id: None,
            verbose: None,
            feedback_influence: None,
            retriever_specific_config: None,
            response_schema: None,
            custom_search_type: None,
            auto_feedback_detection: None,
            neighborhood_depth: None,
            neighborhood_seed_top_k: None,
            include_references: false,
            code_query: None,
        };

        let response = orchestrator.search(&request).await.unwrap();

        let graphs = response
            .graphs
            .expect("graphs should be present when context is fetched");
        let default_graph = graphs
            .get(CONTEXT_LABEL_DEFAULT)
            .expect("default graph should exist");

        assert_eq!(default_graph.nodes.len(), 2);
        assert_eq!(default_graph.edges.len(), 1);
    }

    /// A retriever that answers from whatever store the current scope reaches:
    /// one item naming the scope's dataset (`"shared"` outside one), and none
    /// for a dataset in `empty`.
    struct ScopeEchoRetriever {
        search_type: SearchType,
        empty: Vec<uuid::Uuid>,
    }

    impl ScopeEchoRetriever {
        fn new(search_type: SearchType) -> Self {
            Self {
                search_type,
                empty: Vec::new(),
            }
        }

        fn scope_label() -> String {
            cognee_models::dataset_scope::current_dataset()
                .map_or_else(|| "shared".to_string(), |id| id.to_string())
        }
    }

    #[async_trait]
    impl SearchRetriever for ScopeEchoRetriever {
        fn search_type(&self) -> SearchType {
            self.search_type
        }

        async fn get_context(
            &self,
            _query: &str,
            _params: &SearchParams,
        ) -> Result<SearchContext, SearchError> {
            if cognee_models::dataset_scope::current_dataset()
                .is_some_and(|id| self.empty.contains(&id))
            {
                return Ok(Vec::new());
            }
            Ok(vec![crate::types::SearchItem {
                id: None,
                score: Some(0.9),
                payload: json!({ "text": format!("text of {}", Self::scope_label()) }),
            }])
        }

        async fn completion_messages(
            &self,
            _query: &str,
            context: &SearchContext,
            _session: &SessionContext,
            _params: &SearchParams,
        ) -> Result<Option<Vec<Message>>, SearchError> {
            let texts: Vec<&str> = context
                .iter()
                .filter_map(|item| item.payload["text"].as_str())
                .collect();
            Ok(Some(vec![
                Message::system("system"),
                Message::user(texts.join("|")),
            ]))
        }

        async fn get_completion(
            &self,
            _query: &str,
            context: Option<SearchContext>,
            _session: &SessionContext,
            _params: &SearchParams,
        ) -> Result<SearchOutput, SearchError> {
            match self.search_type {
                SearchType::RagCompletion => Ok(SearchOutput::Text(format!(
                    "answer from {}",
                    Self::scope_label()
                ))),
                _ => Ok(SearchOutput::Items(context.unwrap_or_default())),
            }
        }
    }

    fn echo_orchestrator(retriever: ScopeEchoRetriever) -> super::SearchOrchestrator {
        let mut registry = SearchTypeRegistry::new();
        registry.register(Arc::new(retriever));
        super::SearchOrchestrator::new(registry)
    }

    fn echo_request(search_type: SearchType, datasets: &[uuid::Uuid]) -> SearchRequest {
        let mut request: SearchRequest =
            serde_json::from_value(json!({ "query_text": "hello" })).unwrap();
        request.search_type = search_type;
        request.dataset_ids = Some(datasets.to_vec());
        request
    }

    /// Under per-dataset storage every dataset is searched once, in its own
    /// scope, and answers only from its own store: one entry per dataset, and
    /// the merged response keys each dataset's context by its id.
    #[tokio::test]
    async fn per_dataset_storage_searches_each_dataset_in_its_own_scope() {
        let (a, b) = (uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
        let orchestrator = echo_orchestrator(ScopeEchoRetriever::new(SearchType::Chunks))
            .with_per_dataset_storage(true);
        let mut request = echo_request(SearchType::Chunks, &[a, b]);
        request.only_context = Some(true);

        let results = orchestrator.search_datasets(&request).await.unwrap();
        assert_eq!(
            results.iter().map(|r| r.dataset_id).collect::<Vec<_>>(),
            vec![Some(a), Some(b)],
            "one entry per dataset, in request order"
        );
        for result in &results {
            let id = result.dataset_id.unwrap().to_string();
            let context = result.response.context.as_ref().unwrap();
            assert_eq!(context[&id][0].payload["text"], format!("text of {id}"));
            assert_eq!(
                result.response.datasets.as_deref(),
                Some(result.dataset_id.as_slice())
            );
        }

        let merged = orchestrator.search(&request).await.unwrap();
        let context = merged.context.expect("context keyed per dataset");
        assert_eq!(context.len(), 2);
        assert_eq!(
            context[&a.to_string()][0].payload["text"],
            format!("text of {a}")
        );
        assert_eq!(
            context[&b.to_string()][0].payload["text"],
            format!("text of {b}")
        );
        assert_eq!(merged.datasets, Some(vec![a, b]));
    }

    #[tokio::test]
    async fn concurrent_session_wraps_the_ordered_dataset_fanout_once() {
        struct AnalysisProbe {
            started: Arc<std::sync::atomic::AtomicBool>,
            calls: Arc<std::sync::atomic::AtomicUsize>,
        }

        #[async_trait]
        impl Llm for AnalysisProbe {
            async fn generate(
                &self,
                _messages: Vec<Message>,
                _options: Option<GenerationOptions>,
            ) -> LlmResult<GenerationResponse> {
                Err(LlmError::ConfigError("not used".into()))
            }

            async fn create_structured_output_with_messages_raw(
                &self,
                _messages: Vec<Message>,
                _schema: &serde_json::Value,
                _options: Option<GenerationOptions>,
            ) -> LlmResult<serde_json::Value> {
                self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                self.started
                    .store(true, std::sync::atomic::Ordering::SeqCst);
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                Ok(json!({
                    "response_to_user": null,
                    "query_to_answer": null,
                    "served_context_ratings": [],
                    "candidate_context_updates": [],
                    "previous_answer_rating": null
                }))
            }

            fn model(&self) -> std::borrow::Cow<'_, str> {
                std::borrow::Cow::from("analysis-probe")
            }
        }

        struct FanoutProbe {
            analysis_started: Arc<std::sync::atomic::AtomicBool>,
            completions: Arc<std::sync::atomic::AtomicUsize>,
            scopes: Arc<std::sync::Mutex<Vec<Uuid>>>,
        }

        #[async_trait]
        impl SearchRetriever for FanoutProbe {
            fn search_type(&self) -> SearchType {
                SearchType::RagCompletion
            }

            async fn get_context(
                &self,
                _query: &str,
                _params: &SearchParams,
            ) -> Result<SearchContext, SearchError> {
                let dataset = cognee_models::dataset_scope::current_dataset().unwrap();
                self.scopes.lock().unwrap().push(dataset);
                Ok(vec![crate::types::SearchItem {
                    id: None,
                    score: Some(1.0),
                    payload: json!({"dataset_id": dataset, "text": dataset.to_string()}),
                }])
            }

            async fn get_completion(
                &self,
                _query: &str,
                _context: Option<SearchContext>,
                _session: &SessionContext,
                _params: &SearchParams,
            ) -> Result<SearchOutput, SearchError> {
                tokio::time::timeout(std::time::Duration::from_secs(1), async {
                    while !self
                        .analysis_started
                        .load(std::sync::atomic::Ordering::SeqCst)
                    {
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .expect("analysis and answer lanes must overlap");
                self.completions
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(SearchOutput::Text(format!(
                    "answer from {}",
                    cognee_models::dataset_scope::current_dataset().unwrap()
                )))
            }
        }

        let (a, b, user) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        let started = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let analysis_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let completions = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let scopes = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut registry = SearchTypeRegistry::new();
        registry.register(Arc::new(FanoutProbe {
            analysis_started: Arc::clone(&started),
            completions: Arc::clone(&completions),
            scopes: Arc::clone(&scopes),
        }));
        let dir = tempfile::tempdir().unwrap();
        let manager = Arc::new(SessionManager::new(Arc::new(FsSessionStore::new(
            dir.path(),
        ))));
        manager
            .save_qa(
                Some("fanout"),
                Some(&user.to_string()),
                "prior",
                "prior answer",
                None,
                None,
                None,
            )
            .await
            .unwrap();
        // The deployment's LLM is routed, as the builder wires it, and the
        // search runs under a per-call LLM: the analysis lane, spawned on its
        // own task, must still reach the per-call one through `propagate`.
        let deployment_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let deployment: Arc<dyn Llm> = Arc::new(AnalysisProbe {
            started: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            calls: Arc::clone(&deployment_calls),
        });
        let orchestrator = super::SearchOrchestrator::new(registry)
            .with_per_dataset_storage(true)
            .with_session_manager(Arc::clone(&manager))
            .with_llm(Arc::new(crate::engine_override::RoutedLlm::new(deployment)))
            .with_auto_feedback_default(true)
            .with_session_search_mode(crate::SessionSearchMode::Concurrent);
        let per_call = crate::EngineOverride {
            llm: Some(Arc::new(AnalysisProbe {
                started,
                calls: Arc::clone(&analysis_calls),
            })),
            embedding: None,
        };
        let mut request = echo_request(SearchType::RagCompletion, &[a, b]);
        request.user_id = Some(user);
        request.session_id = Some("fanout".into());
        request.use_combined_context = Some(true);

        let results = crate::engine_override::with_engine_override(
            per_call,
            orchestrator.search_datasets(&request),
        )
        .await
        .unwrap();

        assert_eq!(
            results.iter().map(|r| r.dataset_id).collect::<Vec<_>>(),
            vec![Some(a), Some(b)]
        );
        assert_eq!(analysis_calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(
            deployment_calls.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "the spawned analysis ran with the per-call LLM"
        );
        assert_eq!(completions.load(std::sync::atomic::Ordering::SeqCst), 2);
        let mut seen = scopes.lock().unwrap().clone();
        seen.sort_unstable();
        // Each dataset runs the raw and conversational retrieval lanes in the
        // same dataset scope before their results are merged.
        let mut expected = vec![a, a, b, b];
        expected.sort_unstable();
        assert_eq!(seen, expected, "each retrieval stayed in its dataset scope");
        let entries = manager
            .get_session(Some("fanout"), Some(&user.to_string()))
            .await
            .unwrap();
        assert_eq!(entries.len(), 2, "the fan-out persists one logical turn");
        assert_eq!(entries[1].question, "hello");
        assert_eq!(
            entries[1].answer,
            format!("answer from {a}\n\nanswer from {b}")
        );
    }

    /// Completions merge into one answer per dataset.
    #[tokio::test]
    async fn per_dataset_completions_merge_into_one_answer_per_dataset() {
        let (a, b) = (uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
        let orchestrator = echo_orchestrator(ScopeEchoRetriever::new(SearchType::RagCompletion))
            .with_per_dataset_storage(true);
        let response = orchestrator
            .search(&echo_request(SearchType::RagCompletion, &[a, b]))
            .await
            .unwrap();
        match response.result {
            SearchOutput::Texts(texts) => assert_eq!(
                texts,
                vec![format!("answer from {a}"), format!("answer from {b}")]
            ),
            other => panic!("expected one answer per dataset, got {other:?}"),
        }
    }

    /// Over the shared store a search runs once, unscoped, whatever datasets
    /// it names: Python's non-ACL mode. Nothing is filtered by dataset.
    #[tokio::test]
    async fn the_shared_store_is_searched_once_unscoped() {
        let (a, b) = (uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
        let orchestrator = echo_orchestrator(ScopeEchoRetriever::new(SearchType::Chunks));
        let mut request = echo_request(SearchType::Chunks, &[a, b]);
        request.only_context = Some(true);

        let results = orchestrator.search_datasets(&request).await.unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(
            results[0].dataset_id, None,
            "two datasets named, none recorded"
        );
        let context = results[0].response.context.as_ref().unwrap();
        assert_eq!(
            context[CONTEXT_LABEL_DEFAULT][0].payload["text"],
            "text of shared"
        );

        let single = orchestrator
            .search_datasets(&echo_request(SearchType::Chunks, &[a]))
            .await
            .unwrap();
        assert_eq!(
            single[0].dataset_id,
            Some(a),
            "exactly one dataset is recorded"
        );
    }

    /// #358 (SDK-1994). An `AclDb` attached over the shared store (per-dataset
    /// storage off) is a gate, not a filter — Python's non-ACL branch
    /// (topoteretes/cognee@351fc327 `search.py:249-251`, `:592-638`): the
    /// named datasets are authorized, then one unscoped search runs. Named
    /// datasets the caller may read get exactly one search outside any dataset
    /// scope (results are not narrowed to them); one it may not read is
    /// `PermissionDenied`. A request naming no dataset gets that same unscoped
    /// search — not the readable-datasets fan-out of per-dataset storage, and
    /// not an empty result for a caller with no grants. Scoping results to
    /// datasets needs per-dataset storage (`ENABLE_BACKEND_ACCESS_CONTROL`).
    #[tokio::test]
    async fn an_acl_over_the_shared_store_authorizes_then_searches_once_unscoped() {
        let caller = Uuid::new_v4();
        let (readable, readable_too, unreadable) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        let acl = Arc::new(cognee_test_utils::MockAclDb::new());
        for dataset in [readable, readable_too] {
            acl.grant_permission(caller, dataset, "read")
                .await
                .expect("grant");
        }
        // The unreadable dataset exists in the ACL, readable by someone else.
        acl.grant_permission(Uuid::new_v4(), unreadable, "read")
            .await
            .expect("grant");
        let orchestrator = echo_orchestrator(ScopeEchoRetriever::new(SearchType::Chunks))
            .with_acl_db(acl as Arc<dyn AclDb>);
        assert!(orchestrator.has_acl_db());
        assert!(!orchestrator.per_dataset_storage());

        // (a) Authorized: one result, from one search outside any dataset scope.
        let mut request = echo_request(SearchType::Chunks, &[readable]);
        request.user_id = Some(caller);
        request.only_context = Some(true);
        let results = orchestrator
            .search_datasets(&request)
            .await
            .expect("an authorized dataset is searched");
        assert_eq!(results.len(), 1, "one search, not one per dataset");
        assert_eq!(results[0].dataset_id, Some(readable));
        let context = results[0].response.context.as_ref().expect("context");
        let items = &context[CONTEXT_LABEL_DEFAULT];
        assert_eq!(items.len(), 1);
        assert_eq!(
            items[0].payload["text"], "text of shared",
            "the search ran unscoped over the shared store"
        );

        // (a') Two authorized datasets: still one search, not one per dataset.
        let mut request = echo_request(SearchType::Chunks, &[readable, readable_too]);
        request.user_id = Some(caller);
        request.only_context = Some(true);
        let results = orchestrator
            .search_datasets(&request)
            .await
            .expect("authorized datasets are searched");
        assert_eq!(results.len(), 1, "one search, not one per dataset");
        assert_eq!(
            results[0].dataset_id, None,
            "two datasets named, none recorded"
        );
        let context = results[0].response.context.as_ref().expect("context");
        assert_eq!(
            context[CONTEXT_LABEL_DEFAULT][0].payload["text"],
            "text of shared"
        );

        // (c) No dataset named: the same unscoped search, for a caller with no
        // grants and for a request with no caller at all.
        for user_id in [Some(Uuid::new_v4()), None] {
            let mut request = echo_request(SearchType::Chunks, &[]);
            request.dataset_ids = None;
            request.user_id = user_id;
            request.only_context = Some(true);
            let results = orchestrator
                .search_datasets(&request)
                .await
                .expect("a search naming no dataset runs unscoped");
            assert_eq!(results.len(), 1, "{user_id:?}: one unscoped search");
            assert_eq!(results[0].dataset_id, None);
            let context = results[0].response.context.as_ref().expect("context");
            assert_eq!(
                context[CONTEXT_LABEL_DEFAULT][0].payload["text"], "text of shared",
                "{user_id:?}: not empty, not narrowed"
            );
        }

        // (b) Unauthorized: denied, even alongside an authorized dataset.
        for datasets in [vec![unreadable], vec![readable, unreadable]] {
            let mut request = echo_request(SearchType::Chunks, &datasets);
            request.user_id = Some(caller);
            let err = orchestrator
                .search_datasets(&request)
                .await
                .expect_err("an unreadable dataset is denied");
            assert!(
                matches!(err, SearchError::PermissionDenied(_)),
                "{datasets:?}: {err:?}"
            );
        }
    }

    /// `only_context` over several datasets builds one prompt per dataset,
    /// each from that dataset's own context, keyed like `response.context`;
    /// the top-level prompt is the first dataset's. A dataset with no context
    /// gets no prompt.
    #[tokio::test]
    async fn only_context_builds_one_prompt_per_dataset() {
        let (a, b, c) = (
            uuid::Uuid::new_v4(),
            uuid::Uuid::new_v4(),
            uuid::Uuid::new_v4(),
        );
        let orchestrator = echo_orchestrator(ScopeEchoRetriever {
            search_type: SearchType::RagCompletion,
            empty: vec![c],
        })
        .with_per_dataset_storage(true);
        let mut request = echo_request(SearchType::RagCompletion, &[a, b, c]);
        request.only_context = Some(true);

        let response = orchestrator.search(&request).await.unwrap();

        let prompts = response.prompts.expect("one prompt per dataset");
        assert_eq!(prompts.len(), 2, "dataset C has no context, so no prompt");
        assert_eq!(prompts[&a.to_string()].user_prompt, format!("text of {a}"));
        assert_eq!(prompts[&b.to_string()].user_prompt, format!("text of {b}"));
        assert_eq!(
            response.user_prompt.as_deref(),
            Some(prompts[&a.to_string()].user_prompt.as_str()),
            "the top-level prompt is the first dataset's"
        );
    }

    /// A dataset with nothing to search gets an empty entry and its reason;
    /// the search fails only when every dataset is in that state (Python's
    /// `_collect_dataset_results`).
    #[tokio::test]
    async fn a_dataset_without_data_fails_the_search_only_when_all_do() {
        struct EmptyIn(Vec<uuid::Uuid>);

        #[async_trait]
        impl SearchRetriever for EmptyIn {
            fn search_type(&self) -> SearchType {
                SearchType::Chunks
            }

            async fn get_context(
                &self,
                _query: &str,
                _params: &SearchParams,
            ) -> Result<SearchContext, SearchError> {
                let current = cognee_models::dataset_scope::current_dataset();
                if current.is_some_and(|id| self.0.contains(&id)) {
                    return Err(SearchError::NotFound("graph is empty".to_string()));
                }
                Ok(Vec::new())
            }

            async fn get_completion(
                &self,
                _query: &str,
                context: Option<SearchContext>,
                _session: &SessionContext,
                _params: &SearchParams,
            ) -> Result<SearchOutput, SearchError> {
                Ok(SearchOutput::Items(context.unwrap_or_default()))
            }
        }

        let (a, b) = (uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
        let mut registry = SearchTypeRegistry::new();
        registry.register(Arc::new(EmptyIn(vec![a])));
        let orchestrator = super::SearchOrchestrator::new(registry).with_per_dataset_storage(true);

        let results = orchestrator
            .search_datasets(&echo_request(SearchType::Chunks, &[a, b]))
            .await
            .unwrap();
        assert_eq!(results[0].error.as_deref(), Some("graph is empty"));
        assert_eq!(results[1].error, None);

        // One dataset: the retriever's own reason.
        let error = orchestrator
            .search_datasets(&echo_request(SearchType::Chunks, &[a]))
            .await
            .unwrap_err();
        assert!(
            matches!(&error, SearchError::NotFound(m) if m == "graph is empty"),
            "{error:?}"
        );

        // Several, all empty: one error naming each.
        let mut registry = SearchTypeRegistry::new();
        registry.register(Arc::new(EmptyIn(vec![a, b])));
        let orchestrator = super::SearchOrchestrator::new(registry).with_per_dataset_storage(true);
        let error = orchestrator
            .search_datasets(&echo_request(SearchType::Chunks, &[a, b]))
            .await
            .unwrap_err();
        match error {
            SearchError::NotFound(message) => {
                assert!(message.contains(&a.to_string()), "{message}");
                assert!(message.contains(&b.to_string()), "{message}");
                assert!(message.contains("graph is empty"), "{message}");
            }
            other => panic!("expected NotFound, got {other:?}"),
        }
    }

    /// Under per-dataset storage an `only_context` text result (GRAPH_REPORT's
    /// bare report) survives a dataset without data searched before it, and
    /// is not written to the session: a preview is not an answer.
    #[tokio::test]
    async fn per_dataset_only_context_text_survives_an_empty_dataset_and_writes_no_turn() {
        struct ReportIn(uuid::Uuid);

        #[async_trait]
        impl SearchRetriever for ReportIn {
            fn search_type(&self) -> SearchType {
                SearchType::GraphReport
            }

            async fn get_context(
                &self,
                _query: &str,
                _params: &SearchParams,
            ) -> Result<SearchContext, SearchError> {
                if cognee_models::dataset_scope::current_dataset() == Some(self.0) {
                    return Ok(vec![crate::types::SearchItem {
                        id: None,
                        score: None,
                        payload: json!({ "report": "the report" }),
                    }]);
                }
                Err(SearchError::NotFound("graph is empty".to_string()))
            }

            async fn get_completion(
                &self,
                _query: &str,
                _context: Option<SearchContext>,
                _session: &SessionContext,
                _params: &SearchParams,
            ) -> Result<SearchOutput, SearchError> {
                Ok(SearchOutput::Text("an answer".to_string()))
            }

            async fn only_context_output(
                &self,
                _query: &str,
                context: &SearchContext,
                _params: &SearchParams,
            ) -> Result<Option<SearchOutput>, SearchError> {
                Ok(context[0].payload["report"]
                    .as_str()
                    .map(|report| SearchOutput::Text(report.to_string())))
            }
        }

        let (empty, full) = (Uuid::new_v4(), Uuid::new_v4());
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(cognee_session::FsSessionStore::new(
            dir.path().join("sessions"),
        ));
        let mut registry = SearchTypeRegistry::new();
        registry.register(Arc::new(ReportIn(full)));
        let orchestrator = super::SearchOrchestrator::new(registry)
            .with_per_dataset_storage(true)
            .with_session_manager(Arc::new(cognee_session::SessionManager::new(store.clone())));

        let mut request = echo_request(SearchType::GraphReport, &[empty, full]);
        request.only_context = Some(true);
        request.session_id = Some("preview".to_string());
        let response = orchestrator.search(&request).await.unwrap();

        assert!(
            matches!(&response.result, SearchOutput::Texts(texts) if texts == &["the report"]),
            "{:?}",
            response.result
        );
        use cognee_session::SessionStore;
        assert!(
            store
                .get_all_qa_entries("preview", None)
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn merges_scoped_context_when_combined_context_enabled() {
        let dataset_a = uuid::Uuid::new_v4();
        let dataset_b = uuid::Uuid::new_v4();

        struct FakeDatasetRetriever {
            dataset_a: uuid::Uuid,
            dataset_b: uuid::Uuid,
        }

        #[async_trait]
        impl SearchRetriever for FakeDatasetRetriever {
            fn search_type(&self) -> SearchType {
                SearchType::Chunks
            }

            async fn get_context(
                &self,
                _query: &str,
                _params: &SearchParams,
            ) -> Result<SearchContext, SearchError> {
                Ok(vec![
                    crate::types::SearchItem {
                        id: None,
                        score: Some(0.9),
                        payload: json!({
                            "dataset_id": self.dataset_a.to_string(),
                            "text": "A context"
                        }),
                    },
                    crate::types::SearchItem {
                        id: None,
                        score: Some(0.8),
                        payload: json!({
                            "dataset_id": self.dataset_b.to_string(),
                            "text": "B context"
                        }),
                    },
                ])
            }

            async fn get_completion(
                &self,
                _query: &str,
                context: Option<SearchContext>,
                _session: &SessionContext,
                _params: &SearchParams,
            ) -> Result<SearchOutput, SearchError> {
                Ok(SearchOutput::Items(context.unwrap_or_default()))
            }
        }

        let mut registry = SearchTypeRegistry::new();
        registry.register(Arc::new(FakeDatasetRetriever {
            dataset_a,
            dataset_b,
        }));

        let orchestrator = super::SearchOrchestrator::new(registry);

        let request = SearchRequest {
            query_text: "hello".to_string(),
            search_type: SearchType::Chunks,
            top_k: Some(3),
            datasets: None,
            dataset_ids: Some(vec![dataset_a, dataset_b]),
            system_prompt: None,
            system_prompt_path: None,
            only_context: Some(false),
            use_combined_context: Some(true),
            session_id: None,
            node_type: None,
            node_name: None,
            node_name_filter_operator: None,
            wide_search_top_k: None,
            triplet_distance_penalty: None,
            user_id: None,
            tenant_id: None,
            verbose: Some(true),
            feedback_influence: None,
            retriever_specific_config: None,
            response_schema: None,
            custom_search_type: None,
            auto_feedback_detection: None,
            neighborhood_depth: None,
            neighborhood_seed_top_k: None,
            include_references: false,
            code_query: None,
        };

        let response = orchestrator.search(&request).await.unwrap();

        match response.result {
            SearchOutput::Items(items) => assert_eq!(items.len(), 2),
            _ => panic!("expected items output"),
        }

        let context = response.context.expect("combined context must exist");
        assert!(context.contains_key(CONTEXT_LABEL_COMBINED));
    }

    #[tokio::test]
    async fn persists_query_and_result_by_default() {
        let mut registry = SearchTypeRegistry::new();
        registry.register(Arc::new(FakeChunksRetriever));

        let db = connect("sqlite::memory:").await.unwrap();
        initialize(&db).await.unwrap();
        let db = Arc::new(db);
        let orchestrator = super::SearchOrchestrator::new(registry)
            .with_database(db.clone() as Arc<dyn SearchHistoryDb>);

        let request = SearchRequest {
            query_text: "hello".to_string(),
            search_type: SearchType::Chunks,
            top_k: Some(3),
            datasets: None,
            dataset_ids: None,
            system_prompt: None,
            system_prompt_path: None,
            only_context: Some(false),
            use_combined_context: Some(false),
            session_id: None,
            node_type: None,
            node_name: None,
            node_name_filter_operator: None,
            wide_search_top_k: None,
            triplet_distance_penalty: None,
            user_id: None,
            tenant_id: None,
            verbose: None,
            feedback_influence: None,
            retriever_specific_config: None,
            response_schema: None,
            custom_search_type: None,
            auto_feedback_detection: None,
            neighborhood_depth: None,
            neighborhood_seed_top_k: None,
            include_references: false,
            code_query: None,
        };

        let _ = orchestrator.search(&request).await.unwrap();

        let history = orchestrator.get_history(None, Some(10)).await.unwrap();
        assert_eq!(history.len(), 2);
        assert!(
            history
                .iter()
                .any(|entry| entry.entry_type == SearchHistoryEntryType::Query)
        );
        assert!(
            history
                .iter()
                .any(|entry| entry.entry_type == SearchHistoryEntryType::Result)
        );
    }

    async fn history_orchestrator(logging: bool) -> super::SearchOrchestrator {
        let mut registry = SearchTypeRegistry::new();
        registry.register(Arc::new(FakeChunksRetriever));
        let db = connect("sqlite::memory:").await.unwrap();
        initialize(&db).await.unwrap();
        super::SearchOrchestrator::new(registry)
            .with_database(Arc::new(db) as Arc<dyn SearchHistoryDb>)
            .with_search_history_logging(logging)
    }

    #[tokio::test]
    async fn no_history_is_recorded_when_logging_is_off() {
        let orchestrator = history_orchestrator(false).await;
        let request: SearchRequest =
            serde_json::from_str(r#"{"query_text": "hello", "search_type": "CHUNKS"}"#).unwrap();

        orchestrator.search(&request).await.unwrap();

        let history = orchestrator.get_history(None, Some(10)).await.unwrap();
        assert!(history.is_empty());
    }

    #[tokio::test]
    async fn history_records_the_dataset_and_type() {
        let orchestrator = history_orchestrator(true).await;
        let dataset = uuid::Uuid::new_v4();
        let json = format!(
            r#"{{"query_text": "hello", "search_type": "CHUNKS", "dataset_ids": ["{dataset}"]}}"#
        );
        let request: SearchRequest = serde_json::from_str(&json).unwrap();

        orchestrator.search(&request).await.unwrap();

        let history = orchestrator.get_history(None, Some(10)).await.unwrap();
        assert_eq!(history.len(), 2);
        assert!(
            history
                .iter()
                .all(|entry| entry.dataset_id == Some(dataset))
        );
        let query = history
            .iter()
            .find(|entry| entry.entry_type == SearchHistoryEntryType::Query)
            .unwrap();
        assert_eq!(query.query_type.as_deref(), Some("CHUNKS"));
    }

    #[tokio::test]
    async fn search_batch_returns_one_response_per_request() {
        let mut registry = SearchTypeRegistry::new();
        registry.register(Arc::new(FakeChunksRetriever));

        let orchestrator = super::SearchOrchestrator::new(registry);

        let requests = vec![
            SearchRequest {
                query_text: "first".to_string(),
                search_type: SearchType::Chunks,
                top_k: Some(3),
                datasets: None,
                dataset_ids: None,
                system_prompt: None,
                system_prompt_path: None,
                only_context: Some(false),
                use_combined_context: Some(false),
                session_id: None,
                node_type: None,
                node_name: None,
                node_name_filter_operator: None,
                wide_search_top_k: None,
                triplet_distance_penalty: None,
                user_id: None,
                tenant_id: None,
                verbose: None,
                feedback_influence: None,
                retriever_specific_config: None,
                response_schema: None,
                custom_search_type: None,
                auto_feedback_detection: None,
                neighborhood_depth: None,
                neighborhood_seed_top_k: None,
                include_references: false,
                code_query: None,
            },
            SearchRequest {
                query_text: "second".to_string(),
                search_type: SearchType::Chunks,
                top_k: Some(3),
                datasets: None,
                dataset_ids: None,
                system_prompt: None,
                system_prompt_path: None,
                only_context: Some(false),
                use_combined_context: Some(false),
                session_id: None,
                node_type: None,
                node_name: None,
                node_name_filter_operator: None,
                wide_search_top_k: None,
                triplet_distance_penalty: None,
                user_id: None,
                tenant_id: None,
                verbose: None,
                feedback_influence: None,
                retriever_specific_config: None,
                response_schema: None,
                custom_search_type: None,
                auto_feedback_detection: None,
                neighborhood_depth: None,
                neighborhood_seed_top_k: None,
                include_references: false,
                code_query: None,
            },
        ];

        let responses = orchestrator.search_batch(&requests).await.unwrap();

        assert_eq!(responses.len(), 2);
        for response in &responses {
            match &response.result {
                SearchOutput::Text(answer) => assert_eq!(answer, "answer value"),
                _ => panic!("unexpected output kind"),
            }
        }
    }

    #[tokio::test]
    async fn routes_to_community_retriever_by_name() {
        let registry = SearchTypeRegistry::new();
        let orchestrator = super::SearchOrchestrator::new(registry)
            .with_community_retriever("my_custom", Arc::new(FakeChunksRetriever));

        let request = SearchRequest {
            query_text: "hello".to_string(),
            search_type: SearchType::Chunks,
            top_k: Some(3),
            datasets: None,
            dataset_ids: None,
            system_prompt: None,
            system_prompt_path: None,
            only_context: Some(false),
            use_combined_context: Some(false),
            session_id: None,
            node_type: None,
            node_name: None,
            node_name_filter_operator: None,
            wide_search_top_k: None,
            triplet_distance_penalty: None,
            user_id: None,
            tenant_id: None,
            verbose: None,
            feedback_influence: None,
            retriever_specific_config: None,
            response_schema: None,
            custom_search_type: Some("my_custom".to_string()),
            auto_feedback_detection: None,
            neighborhood_depth: None,
            neighborhood_seed_top_k: None,
            include_references: false,
            code_query: None,
        };

        let response = orchestrator.search(&request).await.unwrap();

        match response.result {
            SearchOutput::Text(answer) => assert_eq!(answer, "answer value"),
            _ => panic!("unexpected output kind"),
        }
    }

    // ---- Dataset-name resolution tests -----------------------------------
    //
    // These tests pin the behavior of `SearchRequest.datasets` (name
    // strings): they must be resolved to UUIDs against the metadata DB
    // before the dataset-scope filter runs. Each test documents the
    // expected behavior and how it's verified.

    /// Local fixture for the resolution tests: a store holding one chunk of
    /// `dataset_a` and one of `dataset_b`. Inside a dataset's scope (per-dataset
    /// storage) it answers with that dataset's chunk only — its own database —
    /// and outside every scope (the shared store) with both.
    struct ResolutionFixtureRetriever {
        dataset_a: uuid::Uuid,
        dataset_b: uuid::Uuid,
    }

    #[async_trait]
    impl SearchRetriever for ResolutionFixtureRetriever {
        fn search_type(&self) -> SearchType {
            SearchType::Chunks
        }

        fn dataset_scoping(&self) -> crate::retrievers::DatasetScoping {
            // Fixture items carry `dataset_id`.
            crate::retrievers::DatasetScoping::Membership
        }

        async fn get_context(
            &self,
            _query: &str,
            _params: &SearchParams,
        ) -> Result<SearchContext, SearchError> {
            let item = |dataset: uuid::Uuid, text: &str, score: f32| crate::types::SearchItem {
                id: None,
                score: Some(score),
                payload: json!({ "dataset_id": dataset.to_string(), "text": text }),
            };
            let all = vec![
                item(self.dataset_a, "A context", 0.9),
                item(self.dataset_b, "B context", 0.8),
            ];
            Ok(match cognee_models::dataset_scope::current_dataset() {
                Some(scope) => all
                    .into_iter()
                    .filter(|i| i.payload["dataset_id"] == scope.to_string())
                    .collect(),
                None => all,
            })
        }

        /// Like every built-in retriever: a provided context, else its own.
        async fn get_completion(
            &self,
            query: &str,
            context: Option<SearchContext>,
            _session: &SessionContext,
            params: &SearchParams,
        ) -> Result<SearchOutput, SearchError> {
            let context = match context {
                Some(context) => context,
                None => self.get_context(query, params).await?,
            };
            Ok(SearchOutput::Items(context))
        }
    }

    fn dataset_request_template() -> SearchRequest {
        SearchRequest {
            query_text: "hello".to_string(),
            search_type: SearchType::Chunks,
            top_k: Some(3),
            datasets: None,
            dataset_ids: None,
            system_prompt: None,
            system_prompt_path: None,
            only_context: Some(true),
            use_combined_context: Some(false),
            session_id: None,
            node_type: None,
            node_name: None,
            node_name_filter_operator: None,
            wide_search_top_k: None,
            triplet_distance_penalty: None,
            user_id: None,
            tenant_id: None,
            verbose: None,
            feedback_influence: None,
            retriever_specific_config: None,
            response_schema: None,
            custom_search_type: None,
            auto_feedback_detection: None,
            neighborhood_depth: None,
            neighborhood_seed_top_k: None,
            include_references: false,
            code_query: None,
        }
    }

    async fn fresh_db() -> Arc<cognee_database::DatabaseConnection> {
        let db = connect("sqlite::memory:").await.unwrap();
        initialize(&db).await.unwrap();
        Arc::new(db)
    }

    async fn seed_dataset(
        db: &cognee_database::DatabaseConnection,
        name: &str,
        owner: Uuid,
    ) -> Dataset {
        db_ops::datasets::create_dataset(
            db,
            Dataset::new(name.to_string(), owner, None, Uuid::new_v4()),
        )
        .await
        .expect("seed dataset")
    }

    async fn seed_dataset_in_tenant(
        db: &cognee_database::DatabaseConnection,
        name: &str,
        owner: Uuid,
        tenant: Uuid,
    ) -> Dataset {
        db_ops::datasets::create_dataset(
            db,
            Dataset::new(name.to_string(), owner, Some(tenant), Uuid::new_v4()),
        )
        .await
        .expect("seed dataset")
    }

    /// Scenario: caller passes a known dataset name in `datasets` and no
    /// `dataset_ids`.
    /// Expected: the orchestrator looks the name up against the metadata
    /// DB, populates `dataset_ids` with the resolved UUID, and the
    /// post-search scope filter restricts the response context map to
    /// that UUID only.
    /// Verification: seed one dataset named `"real"` for `owner`, fire a
    /// retriever that emits one chunk for that UUID and one for an
    /// unrelated UUID, and assert the response context contains only the
    /// resolved UUID's bucket.
    #[tokio::test]
    async fn resolves_dataset_names_to_ids_and_scopes_results() {
        let owner = Uuid::new_v4();
        let db = fresh_db().await;
        let dataset = seed_dataset(&db, "real", owner).await;
        let other = Uuid::new_v4();

        let mut registry = SearchTypeRegistry::new();
        registry.register(Arc::new(ResolutionFixtureRetriever {
            dataset_a: dataset.id,
            dataset_b: other,
        }));
        let orchestrator = super::SearchOrchestrator::new(registry)
            .with_per_dataset_storage(true)
            .with_dataset_resolver(db as Arc<dyn IngestDb>);

        let request = SearchRequest {
            datasets: Some(vec!["real".into()]),
            user_id: Some(owner),
            tenant_id: None,
            ..dataset_request_template()
        };

        let response = orchestrator.search(&request).await.unwrap();
        let context_map = response.context.expect("scoped context map");
        assert!(context_map.contains_key(&dataset.id.to_string()));
        assert!(!context_map.contains_key(&other.to_string()));
    }

    /// Scenario: dataset `"shared_name"` exists for owner A; a search
    /// request from owner B passes `datasets: ["shared_name"]`.
    /// Expected: name resolution is owner-scoped — owner B cannot see
    /// owner A's dataset, so the lookup returns no match and the
    /// orchestrator surfaces `DatasetNotFound`. This guarantees the name
    /// filter never leaks rows across user boundaries.
    /// Verification: seed the dataset under owner A, run the search as
    /// owner B, assert `DatasetNotFound` is returned.
    #[tokio::test]
    async fn dataset_name_resolution_is_owner_scoped() {
        let owner_a = Uuid::new_v4();
        let owner_b = Uuid::new_v4();
        let db = fresh_db().await;
        let _ = seed_dataset(&db, "shared_name", owner_a).await;

        let mut registry = SearchTypeRegistry::new();
        registry.register(Arc::new(FakeChunksRetriever));
        let orchestrator =
            super::SearchOrchestrator::new(registry).with_dataset_resolver(db as Arc<dyn IngestDb>);

        let request = SearchRequest {
            datasets: Some(vec!["shared_name".into()]),
            user_id: Some(owner_b),
            tenant_id: None,
            ..dataset_request_template()
        };

        let err = orchestrator.search(&request).await.expect_err("must error");
        assert!(
            matches!(err, SearchError::DatasetNotFound(_)),
            "got {err:?}"
        );
    }

    /// Scenario: no `AclDb` (the bindings' wiring — resolver only). The owner
    /// has datasets in tenant A and tenant B, and asks for tenant B's id while
    /// scoped to tenant A.
    /// Expected: `PermissionDenied`. The ownership fallback lists by owner
    /// alone, which spans every tenant, so without a tenant filter an explicit
    /// id from another tenant sailed through — and the bindings let one handle
    /// write under several tenants (`add`'s `tenant` opt), so this is
    /// reachable. Python applies the same `dataset.tenant_id == user.tenant_id`
    /// filter.
    /// Verification: seed one dataset per tenant, request B's id with
    /// `tenant_id = Some(tenant_a)`, assert denial; then repeat with the
    /// matching tenant and assert it succeeds.
    #[tokio::test]
    async fn explicit_ids_are_tenant_scoped_without_an_acl() {
        let owner = Uuid::new_v4();
        let tenant_a = Uuid::new_v4();
        let tenant_b = Uuid::new_v4();
        let db = fresh_db().await;
        let ds_a = seed_dataset_in_tenant(&db, "a", owner, tenant_a).await;
        let ds_b = seed_dataset_in_tenant(&db, "b", owner, tenant_b).await;

        let mut registry = SearchTypeRegistry::new();
        registry.register(Arc::new(FakeChunksRetriever));
        let orchestrator =
            super::SearchOrchestrator::new(registry).with_dataset_resolver(db as Arc<dyn IngestDb>);

        let cross_tenant = SearchRequest {
            dataset_ids: Some(vec![ds_b.id]),
            user_id: Some(owner),
            tenant_id: Some(tenant_a),
            ..dataset_request_template()
        };
        assert!(
            matches!(
                orchestrator
                    .search(&cross_tenant)
                    .await
                    .expect_err("must error"),
                SearchError::PermissionDenied(_)
            ),
            "a dataset id from another tenant must not pass the ownership fallback"
        );

        let same_tenant = SearchRequest {
            dataset_ids: Some(vec![ds_a.id]),
            user_id: Some(owner),
            tenant_id: Some(tenant_a),
            ..dataset_request_template()
        };
        orchestrator
            .search(&same_tenant)
            .await
            .expect("the caller's own tenant must still be reachable by id");
    }

    /// Scenario: an `AclDb` is wired, the caller owns a dataset but holds no
    /// `read` grant on it, and searches by **name**.
    /// Expected: `PermissionDenied` — the same answer they get by id. Python's
    /// `get_authorized_existing_datasets` resolves names via `get_dataset_ids`
    /// and pipes the result into `get_specific_user_permission_datasets`, so
    /// the permission filter covers both paths. Checking only explicit ids
    /// left a bypass: name resolution is owner-scoped, so an owner whose grant
    /// was revoked (or never written) was refused by id and served by name.
    /// Verification: seed a dataset for the owner, grant nothing, search by
    /// name, assert `PermissionDenied` rather than results.
    #[tokio::test]
    async fn dataset_names_are_authorized_against_the_acl_too() {
        let owner = Uuid::new_v4();
        let db = fresh_db().await;
        let dataset = seed_dataset(&db, "ungranted", owner).await;

        let mut registry = SearchTypeRegistry::new();
        registry.register(Arc::new(FakeChunksRetriever));
        // An ACL with no grant at all for this owner.
        let acl: Arc<dyn cognee_database::AclDb> = Arc::new(cognee_test_utils::MockAclDb::new());
        let orchestrator = super::SearchOrchestrator::new(registry)
            .with_dataset_resolver(db as Arc<dyn IngestDb>)
            .with_acl_db(acl);

        let request = SearchRequest {
            datasets: Some(vec!["ungranted".into()]),
            user_id: Some(owner),
            ..dataset_request_template()
        };

        let err = orchestrator.search(&request).await.expect_err("must error");
        assert!(
            matches!(err, SearchError::PermissionDenied(_)),
            "a name must not bypass the ACL the same id is checked against; got {err:?}"
        );
        // And the same dataset by id is denied identically — the two paths
        // must not disagree.
        let by_id = SearchRequest {
            dataset_ids: Some(vec![dataset.id]),
            user_id: Some(owner),
            ..dataset_request_template()
        };
        assert!(matches!(
            orchestrator.search(&by_id).await.expect_err("must error"),
            SearchError::PermissionDenied(_)
        ));
    }

    /// The same shape, but with the `read` grant present: the name resolves
    /// and the search runs. Guards against the authorization above being too
    /// strict and denying a properly-granted owner.
    #[tokio::test]
    async fn a_granted_owner_can_still_search_by_name() {
        let owner = Uuid::new_v4();
        let db = fresh_db().await;
        let dataset = seed_dataset(&db, "granted", owner).await;

        let mock = Arc::new(cognee_test_utils::MockAclDb::new());
        cognee_database::ops::acl::grant_all_permissions_on_dataset_via_trait(
            mock.as_ref(),
            owner,
            dataset.id,
        )
        .await
        .expect("grant");

        let mut registry = SearchTypeRegistry::new();
        registry.register(Arc::new(FakeChunksRetriever));
        let orchestrator = super::SearchOrchestrator::new(registry)
            .with_dataset_resolver(db as Arc<dyn IngestDb>)
            .with_acl_db(mock as Arc<dyn cognee_database::AclDb>);

        let request = SearchRequest {
            datasets: Some(vec!["granted".into()]),
            user_id: Some(owner),
            ..dataset_request_template()
        };

        orchestrator
            .search(&request)
            .await
            .expect("a granted owner must still be able to search by name");
    }

    /// Scenario: the *same* owner has a dataset named `"shared_name"` in
    /// tenant A and another in tenant B; the request carries tenant A.
    /// Expected: name resolution is tenant-scoped as well as owner-scoped,
    /// so only tenant A's row resolves. Python's `get_dataset_ids` filters
    /// on `dataset.owner_id == user.id` **and** `dataset.tenant_id ==
    /// user.tenant_id`; Rust passed `None` for the tenant, which let a name
    /// resolve to whichever row the DB returned first — a cross-tenant leak.
    /// Verification: seed both rows, search as the owner with
    /// `tenant_id = Some(tenant_a)`, and assert the scoped context map
    /// contains tenant A's id and not tenant B's.
    #[tokio::test]
    async fn dataset_name_resolution_is_tenant_scoped() {
        let owner = Uuid::new_v4();
        let tenant_a = Uuid::new_v4();
        let tenant_b = Uuid::new_v4();
        let db = fresh_db().await;
        let ds_a = seed_dataset_in_tenant(&db, "shared_name", owner, tenant_a).await;
        let ds_b = seed_dataset_in_tenant(&db, "shared_name", owner, tenant_b).await;

        let mut registry = SearchTypeRegistry::new();
        registry.register(Arc::new(ResolutionFixtureRetriever {
            dataset_a: ds_a.id,
            dataset_b: ds_b.id,
        }));
        let orchestrator = super::SearchOrchestrator::new(registry)
            .with_per_dataset_storage(true)
            .with_dataset_resolver(db as Arc<dyn IngestDb>);

        let request = SearchRequest {
            datasets: Some(vec!["shared_name".into()]),
            user_id: Some(owner),
            tenant_id: Some(tenant_a),
            ..dataset_request_template()
        };

        let response = orchestrator.search(&request).await.unwrap();
        let context_map = response.context.expect("scoped context map");
        assert!(
            context_map.contains_key(&ds_a.id.to_string()),
            "tenant A's dataset must resolve"
        );
        assert!(
            !context_map.contains_key(&ds_b.id.to_string()),
            "tenant B's same-named dataset must not be reachable from tenant A"
        );
    }

    /// Scenario: a dataset named `"tenant_only"` exists for the owner in
    /// tenant A; the request carries tenant B.
    /// Expected: nothing resolves, so the orchestrator surfaces
    /// `DatasetNotFound` rather than searching another tenant's data.
    /// Verification: seed under tenant A, search with `tenant_id =
    /// Some(tenant_b)`, assert `DatasetNotFound`.
    #[tokio::test]
    async fn dataset_name_from_another_tenant_does_not_resolve() {
        let owner = Uuid::new_v4();
        let tenant_a = Uuid::new_v4();
        let tenant_b = Uuid::new_v4();
        let db = fresh_db().await;
        let _ = seed_dataset_in_tenant(&db, "tenant_only", owner, tenant_a).await;

        let mut registry = SearchTypeRegistry::new();
        registry.register(Arc::new(FakeChunksRetriever));
        let orchestrator =
            super::SearchOrchestrator::new(registry).with_dataset_resolver(db as Arc<dyn IngestDb>);

        let request = SearchRequest {
            datasets: Some(vec!["tenant_only".into()]),
            user_id: Some(owner),
            tenant_id: Some(tenant_b),
            ..dataset_request_template()
        };

        let err = orchestrator.search(&request).await.expect_err("must error");
        assert!(
            matches!(err, SearchError::DatasetNotFound(_)),
            "got {err:?}"
        );
    }

    /// W20/D4. Scenario: no `AclDb`; the owner owns a tenant-less dataset and
    /// one in tenant T1, and searches with **no** tenant.
    /// Expected: the T1 id is `PermissionDenied`, the tenant-less id is
    /// admitted. Python's filter is strict equality, `None` ⇔ NULL
    /// (`get_all_user_permission_datasets.py:49-53`,
    /// `get_dataset_ids.py:34` @37f788bd2) — a tenant-less caller is not a
    /// wildcard.
    #[tokio::test]
    async fn tenantless_explicit_ids_reach_only_tenantless_datasets_without_an_acl() {
        let owner = Uuid::new_v4();
        let t1 = Uuid::new_v4();
        let db = fresh_db().await;
        let untenanted = seed_dataset(&db, "u", owner).await;
        let tenanted = seed_dataset_in_tenant(&db, "t", owner, t1).await;

        let mut registry = SearchTypeRegistry::new();
        registry.register(Arc::new(FakeChunksRetriever));
        let orchestrator =
            super::SearchOrchestrator::new(registry).with_dataset_resolver(db as Arc<dyn IngestDb>);

        let err = orchestrator
            .search(&SearchRequest {
                dataset_ids: Some(vec![tenanted.id]),
                user_id: Some(owner),
                tenant_id: None,
                ..dataset_request_template()
            })
            .await
            .expect_err("a tenanted id must not pass a tenant-less ownership fallback");
        assert!(matches!(err, SearchError::PermissionDenied(_)), "{err:?}");

        orchestrator
            .search(&SearchRequest {
                dataset_ids: Some(vec![untenanted.id]),
                user_id: Some(owner),
                tenant_id: None,
                ..dataset_request_template()
            })
            .await
            .expect("a tenant-less id is reachable from a tenant-less caller");
    }

    /// W20/D4. Scenario: the owner has `"shared"` without a tenant and
    /// `"shared"` in T1; a tenant-less caller searches by that name.
    /// Expected: only the tenant-less row resolves (strict equality). Verified
    /// to fail against the earlier per-name loop over the former tenant-loose
    /// name lookup (removed, SDK-936) with this seed order.
    #[tokio::test]
    async fn tenantless_name_resolves_only_the_tenantless_row() {
        let owner = Uuid::new_v4();
        let t1 = Uuid::new_v4();
        let db = fresh_db().await;
        // The T1 row is seeded **first**: an unordered by-name lookup with no
        // tenant predicate (the former tenant-loose name lookup, removed, SDK-936) then tends to
        // return it, so this test fails on the loose resolution.
        let tenanted = seed_dataset_in_tenant(&db, "shared", owner, t1).await;
        let untenanted = seed_dataset(&db, "shared", owner).await;

        let mut registry = SearchTypeRegistry::new();
        registry.register(Arc::new(ResolutionFixtureRetriever {
            dataset_a: untenanted.id,
            dataset_b: tenanted.id,
        }));
        let orchestrator = super::SearchOrchestrator::new(registry)
            .with_per_dataset_storage(true)
            .with_dataset_resolver(db as Arc<dyn IngestDb>);

        let response = orchestrator
            .search(&SearchRequest {
                datasets: Some(vec!["shared".into()]),
                user_id: Some(owner),
                tenant_id: None,
                ..dataset_request_template()
            })
            .await
            .expect("the tenant-less row resolves");
        let context_map = response.context.expect("scoped context map");
        assert!(context_map.contains_key(&untenanted.id.to_string()));
        assert!(
            !context_map.contains_key(&tenanted.id.to_string()),
            "the T1 row must not be reachable from a tenant-less caller"
        );
        assert_eq!(response.datasets, Some(vec![untenanted.id]));
    }

    /// W20/D4. Scenario: the owner's only `"only_t"` is in T1; a tenant-less
    /// caller searches by that name. Expected: `DatasetNotFound` — unresolved
    /// names never reach the permission check
    /// (`get_authorized_existing_datasets.py:31-40@37f788bd2`).
    #[tokio::test]
    async fn tenantless_name_of_a_tenanted_dataset_does_not_resolve() {
        let owner = Uuid::new_v4();
        let t1 = Uuid::new_v4();
        let db = fresh_db().await;
        let _ = seed_dataset_in_tenant(&db, "only_t", owner, t1).await;

        let mut registry = SearchTypeRegistry::new();
        registry.register(Arc::new(FakeChunksRetriever));
        let orchestrator =
            super::SearchOrchestrator::new(registry).with_dataset_resolver(db as Arc<dyn IngestDb>);

        let err = orchestrator
            .search(&SearchRequest {
                datasets: Some(vec!["only_t".into()]),
                user_id: Some(owner),
                tenant_id: None,
                ..dataset_request_template()
            })
            .await
            .expect_err("must error");
        assert!(
            matches!(err, SearchError::DatasetNotFound(_)),
            "got {err:?}"
        );
    }

    /// W1. Scenario: an ACL is wired; the caller holds `read` on a T2
    /// dataset and nothing on another T2 dataset, and asks for each by id
    /// while acting in T1.
    /// Expected: both are `PermissionDenied` — the same variant, so a grant
    /// in another tenant is indistinguishable from no grant
    /// (`get_specific_user_permission_datasets.py:27-38@37f788bd2`). In T2
    /// the granted id is admitted.
    #[tokio::test]
    async fn acl_explicit_id_granted_only_in_another_tenant_is_denied_like_no_grant() {
        let caller = Uuid::new_v4();
        let t1 = Uuid::new_v4();
        let t2 = Uuid::new_v4();
        let granted = Uuid::new_v4();
        let ungranted = Uuid::new_v4();
        let acl = Arc::new(cognee_test_utils::MockAclDb::new());
        acl.grant_permission(caller, granted, "read")
            .await
            .expect("grant");
        acl.set_dataset_tenant(granted, t2);
        acl.set_dataset_tenant(ungranted, t2);

        let mut registry = SearchTypeRegistry::new();
        registry.register(Arc::new(ResolutionFixtureRetriever {
            dataset_a: granted,
            dataset_b: ungranted,
        }));
        let orchestrator =
            super::SearchOrchestrator::new(registry).with_acl_db(acl as Arc<dyn AclDb>);

        for id in [granted, ungranted] {
            let err = orchestrator
                .search(&SearchRequest {
                    dataset_ids: Some(vec![id]),
                    user_id: Some(caller),
                    tenant_id: Some(t1),
                    ..dataset_request_template()
                })
                .await
                .expect_err("must be denied from T1");
            assert!(matches!(err, SearchError::PermissionDenied(_)), "{err:?}");
        }

        let response = orchestrator
            .search(&SearchRequest {
                dataset_ids: Some(vec![granted]),
                user_id: Some(caller),
                tenant_id: Some(t2),
                ..dataset_request_template()
            })
            .await
            .expect("the grant is admitted in its own tenant");
        assert_eq!(response.datasets, Some(vec![granted]));
    }

    /// Scenario: caller passes a list of dataset names where none of
    /// them exist in the metadata DB.
    /// Expected: the orchestrator returns `SearchError::DatasetNotFound`
    /// rather than silently running an unfiltered search. The error
    /// message includes every missing name so the caller can see exactly
    /// which inputs failed to resolve.
    /// Verification: pass two non-existent names, assert the error
    /// variant is `DatasetNotFound`, and assert the joined error string
    /// contains both names.
    #[tokio::test]
    async fn errors_when_all_dataset_names_are_unknown() {
        let owner = Uuid::new_v4();
        let db = fresh_db().await;

        let mut registry = SearchTypeRegistry::new();
        registry.register(Arc::new(FakeChunksRetriever));
        let orchestrator =
            super::SearchOrchestrator::new(registry).with_dataset_resolver(db as Arc<dyn IngestDb>);

        let request = SearchRequest {
            datasets: Some(vec!["does_not_exist".into(), "also_missing".into()]),
            user_id: Some(owner),
            tenant_id: None,
            ..dataset_request_template()
        };

        let err = orchestrator.search(&request).await.expect_err("must error");
        let SearchError::DatasetNotFound(joined) = err else {
            panic!("expected DatasetNotFound, got {err:?}");
        };
        assert!(
            joined.contains("does_not_exist"),
            "missing names list: {joined:?}"
        );
        assert!(
            joined.contains("also_missing"),
            "missing names list: {joined:?}"
        );
    }

    /// Scenario: caller passes a mix of known and unknown dataset names.
    /// Expected: a typo on one of several `-d` flags must NOT fail the
    /// whole search. The orchestrator drops unknown names (with a
    /// warning), proceeds with the resolved subset, and the response is
    /// scoped to the resolved UUID(s) only.
    /// Verification: seed one dataset named `"real"`, pass
    /// `["real", "missing"]`, assert the search succeeds and the
    /// resulting context contains the resolved UUID's bucket.
    #[tokio::test]
    async fn partial_resolution_drops_unknown_names_and_succeeds() {
        let owner = Uuid::new_v4();
        let db = fresh_db().await;
        let dataset = seed_dataset(&db, "real", owner).await;

        let mut registry = SearchTypeRegistry::new();
        registry.register(Arc::new(ResolutionFixtureRetriever {
            dataset_a: dataset.id,
            dataset_b: Uuid::new_v4(),
        }));
        let orchestrator = super::SearchOrchestrator::new(registry)
            .with_per_dataset_storage(true)
            .with_dataset_resolver(db as Arc<dyn IngestDb>);

        let request = SearchRequest {
            datasets: Some(vec!["real".into(), "missing".into()]),
            user_id: Some(owner),
            tenant_id: None,
            ..dataset_request_template()
        };

        let response = orchestrator
            .search(&request)
            .await
            .expect("partial resolution must succeed");
        let context = response.context.expect("scoped context");
        assert!(context.contains_key(&dataset.id.to_string()));
    }

    /// Scenario: caller passes `datasets: Some(vec![])` — i.e. the
    /// option is set but the list is empty.
    /// Expected: an empty list is treated identically to `None` — no
    /// resolution is attempted, no resolver is required, no scope filter
    /// is applied, and the search runs across everything the retriever
    /// returns. This avoids a confusing failure mode where supplying an
    /// empty `--datasets` flag would error out.
    /// Verification: build an orchestrator with NO resolver wired, fire
    /// a search with an empty `datasets` vec, and assert it succeeds.
    #[tokio::test]
    async fn empty_datasets_vec_behaves_like_none() {
        let mut registry = SearchTypeRegistry::new();
        registry.register(Arc::new(FakeChunksRetriever));
        // Intentionally no .with_dataset_resolver(...) — the empty list
        // must not require one.
        let orchestrator = super::SearchOrchestrator::new(registry);

        let request = SearchRequest {
            datasets: Some(vec![]),
            user_id: None,
            tenant_id: None,
            only_context: Some(false),
            ..dataset_request_template()
        };

        orchestrator
            .search(&request)
            .await
            .expect("empty datasets list must not error");
    }

    /// Scenario: caller passes BOTH `datasets` (names) and `dataset_ids`
    /// (UUIDs).
    /// Expected: explicit `dataset_ids` always win — name resolution is
    /// skipped entirely, the resolver is never consulted, and a bogus
    /// name in `datasets` does not cause an error. This protects API
    /// callers that already know the UUIDs from being affected by name
    /// resolution edge cases.
    /// Verification: register a retriever for an explicit UUID, build an
    /// orchestrator with NO resolver wired, send a request with both a
    /// bogus name and the real UUID, and assert the search succeeds and
    /// scopes to the supplied UUID.
    #[tokio::test]
    async fn dataset_ids_take_precedence_over_names() {
        let id = Uuid::new_v4();
        let mut registry = SearchTypeRegistry::new();
        registry.register(Arc::new(ResolutionFixtureRetriever {
            dataset_a: id,
            dataset_b: Uuid::new_v4(),
        }));
        // No resolver wired — would fail if names were consulted.
        let orchestrator = super::SearchOrchestrator::new(registry).with_per_dataset_storage(true);

        let request = SearchRequest {
            datasets: Some(vec!["bogus".into()]),
            dataset_ids: Some(vec![id]),
            ..dataset_request_template()
        };

        let response = orchestrator
            .search(&request)
            .await
            .expect("explicit dataset_ids must succeed without resolver");
        let context_map = response.context.expect("scoped context");
        assert!(context_map.contains_key(&id.to_string()));
    }

    /// Scenario: the caller passes an explicit `dataset_ids` entry for a
    /// dataset it owns, with a resolver wired.
    /// Expected: the owner check passes and the scope filter applies to
    /// that UUID — authorization must not get in the way of the happy path.
    #[tokio::test]
    async fn owned_dataset_ids_pass_the_owner_check_and_scope_results() {
        let owner = Uuid::new_v4();
        let db = fresh_db().await;
        let dataset = seed_dataset(&db, "mine", owner).await;
        let other = Uuid::new_v4();

        let mut registry = SearchTypeRegistry::new();
        registry.register(Arc::new(ResolutionFixtureRetriever {
            dataset_a: dataset.id,
            dataset_b: other,
        }));
        let orchestrator = super::SearchOrchestrator::new(registry)
            .with_per_dataset_storage(true)
            .with_dataset_resolver(db as Arc<dyn IngestDb>);

        let request = SearchRequest {
            dataset_ids: Some(vec![dataset.id]),
            user_id: Some(owner),
            tenant_id: None,
            ..dataset_request_template()
        };

        let response = orchestrator
            .search(&request)
            .await
            .expect("an owned id must pass the owner check");
        let context_map = response.context.expect("scoped context map");
        assert!(context_map.contains_key(&dataset.id.to_string()));
        assert!(!context_map.contains_key(&other.to_string()));
    }

    /// Scenario: owner A's dataset id is passed by owner B.
    /// Expected: `SearchError::PermissionDenied` before any retriever runs.
    /// Python raises `PermissionDeniedError` from
    /// `get_specific_user_permission_datasets` for the same request; without
    /// this check an explicit UUID was the one filter that skipped the owner
    /// scope the name path enforces, so any caller could read any tenant's
    /// rows by id.
    #[tokio::test]
    async fn foreign_dataset_id_is_permission_denied() {
        let owner_a = Uuid::new_v4();
        let owner_b = Uuid::new_v4();
        let db = fresh_db().await;
        let dataset = seed_dataset(&db, "theirs", owner_a).await;

        let mut registry = SearchTypeRegistry::new();
        registry.register(Arc::new(FakeChunksRetriever));
        let orchestrator =
            super::SearchOrchestrator::new(registry).with_dataset_resolver(db as Arc<dyn IngestDb>);

        let request = SearchRequest {
            dataset_ids: Some(vec![dataset.id]),
            user_id: Some(owner_b),
            tenant_id: None,
            ..dataset_request_template()
        };

        let err = orchestrator.search(&request).await.expect_err("must error");
        assert!(
            matches!(err, SearchError::PermissionDenied(_)),
            "got {err:?}"
        );
    }

    /// Scenario: a well-formed UUID that names no dataset at all.
    /// Expected: the same `PermissionDenied` as a foreign id (Python:
    /// `len(search_datasets) != len(dataset_ids)` raises regardless of why),
    /// so a caller cannot use the error to learn which ids exist.
    #[tokio::test]
    async fn unknown_dataset_id_is_permission_denied() {
        let owner = Uuid::new_v4();
        let db = fresh_db().await;

        let mut registry = SearchTypeRegistry::new();
        registry.register(Arc::new(FakeChunksRetriever));
        let orchestrator =
            super::SearchOrchestrator::new(registry).with_dataset_resolver(db as Arc<dyn IngestDb>);

        let request = SearchRequest {
            dataset_ids: Some(vec![Uuid::new_v4()]),
            user_id: Some(owner),
            tenant_id: None,
            ..dataset_request_template()
        };

        let err = orchestrator.search(&request).await.expect_err("must error");
        assert!(
            matches!(err, SearchError::PermissionDenied(_)),
            "got {err:?}"
        );
    }

    /// Scenario: one owned id and one foreign id in the same request.
    /// Expected: the whole batch is denied — Python does not narrow to the
    /// permitted subset for ids (unlike partial misses on names).
    #[tokio::test]
    async fn mixed_dataset_ids_deny_the_whole_batch() {
        let owner = Uuid::new_v4();
        let stranger = Uuid::new_v4();
        let db = fresh_db().await;
        let mine = seed_dataset(&db, "mine", owner).await;
        let theirs = seed_dataset(&db, "theirs", stranger).await;

        let mut registry = SearchTypeRegistry::new();
        registry.register(Arc::new(FakeChunksRetriever));
        let orchestrator =
            super::SearchOrchestrator::new(registry).with_dataset_resolver(db as Arc<dyn IngestDb>);

        let request = SearchRequest {
            dataset_ids: Some(vec![mine.id, theirs.id]),
            user_id: Some(owner),
            tenant_id: None,
            ..dataset_request_template()
        };

        let err = orchestrator.search(&request).await.expect_err("must error");
        assert!(
            matches!(err, SearchError::PermissionDenied(_)),
            "got {err:?}"
        );
    }

    /// Scenario: `dataset_ids` supplied, resolver wired, but no `user_id`.
    /// Expected: `InvalidInput`, mirroring the name path — the orchestrator
    /// must not skip the owner check just because nobody told it who is
    /// asking.
    #[tokio::test]
    async fn errors_when_dataset_ids_supplied_without_user_id() {
        let owner = Uuid::new_v4();
        let db = fresh_db().await;
        let dataset = seed_dataset(&db, "mine", owner).await;

        let mut registry = SearchTypeRegistry::new();
        registry.register(Arc::new(FakeChunksRetriever));
        let orchestrator =
            super::SearchOrchestrator::new(registry).with_dataset_resolver(db as Arc<dyn IngestDb>);

        let request = SearchRequest {
            dataset_ids: Some(vec![dataset.id]),
            user_id: None,
            tenant_id: None,
            ..dataset_request_template()
        };

        let err = orchestrator.search(&request).await.expect_err("must error");
        assert!(matches!(err, SearchError::InvalidInput(_)), "got {err:?}");
    }

    /// Scenario: an ACL is wired; the caller does NOT own the dataset but
    /// holds a `read` grant on it.
    /// Expected: allowed, and the id reaches the retriever's scope filter.
    /// This is the Python-parity case — `get_all_user_permission_datasets`
    /// is grant-based, so a dataset shared with the caller is readable even
    /// though `list_datasets_by_owner(caller)` would never return it. With
    /// only the ownership fallback this request is a 403.
    #[tokio::test]
    async fn acl_read_grant_admits_a_dataset_the_caller_does_not_own() {
        let owner = Uuid::new_v4();
        let grantee = Uuid::new_v4();
        let db = fresh_db().await;
        let shared = seed_dataset(&db, "shared", owner).await;
        let other = Uuid::new_v4();

        let acl = Arc::new(cognee_test_utils::MockAclDb::new());
        acl.grant_permission(grantee, shared.id, "read")
            .await
            .expect("grant");

        let mut registry = SearchTypeRegistry::new();
        registry.register(Arc::new(ResolutionFixtureRetriever {
            dataset_a: shared.id,
            dataset_b: other,
        }));
        let orchestrator = super::SearchOrchestrator::new(registry)
            .with_per_dataset_storage(true)
            .with_dataset_resolver(db as Arc<dyn IngestDb>)
            .with_acl_db(acl as Arc<dyn AclDb>);

        let request = SearchRequest {
            dataset_ids: Some(vec![shared.id]),
            user_id: Some(grantee),
            tenant_id: None,
            ..dataset_request_template()
        };

        let response = orchestrator
            .search(&request)
            .await
            .expect("an ACL-granted id must pass even when not owned");
        let context_map = response.context.expect("scoped context map");
        assert!(context_map.contains_key(&shared.id.to_string()));
        assert!(!context_map.contains_key(&other.to_string()));
    }

    /// Scenario: an ACL is wired; the requested dataset exists but the
    /// caller holds no `read` grant on it.
    /// Expected: `PermissionDenied`. Ownership must not rescue the request
    /// either — the caller here is the owner, and the ACL path is
    /// authoritative once wired (Python denies an owner whose grant was
    /// revoked, too).
    #[tokio::test]
    async fn acl_wired_without_read_grant_is_permission_denied() {
        let owner = Uuid::new_v4();
        let db = fresh_db().await;
        let dataset = seed_dataset(&db, "mine-but-ungranted", owner).await;

        let acl = Arc::new(cognee_test_utils::MockAclDb::new());
        // A grant for a different permission must not count as `read`.
        acl.grant_permission(owner, dataset.id, "write")
            .await
            .expect("grant");

        let mut registry = SearchTypeRegistry::new();
        registry.register(Arc::new(FakeChunksRetriever));
        let orchestrator = super::SearchOrchestrator::new(registry)
            .with_dataset_resolver(db as Arc<dyn IngestDb>)
            .with_acl_db(acl as Arc<dyn AclDb>);

        let request = SearchRequest {
            dataset_ids: Some(vec![dataset.id]),
            user_id: Some(owner),
            tenant_id: None,
            ..dataset_request_template()
        };

        let err = orchestrator.search(&request).await.expect_err("must error");
        assert!(
            matches!(err, SearchError::PermissionDenied(_)),
            "got {err:?}"
        );
    }

    /// Scenario: an ACL is wired; the caller has a `read` grant on some
    /// dataset, and asks for that one plus a UUID that names nothing.
    /// Expected: the same `PermissionDenied`, with the same message, as an
    /// existing-but-ungranted id — the ACL path must not become an existence
    /// oracle. Python compares set lengths and never says which id failed.
    #[tokio::test]
    async fn acl_wired_unknown_id_is_indistinguishable_from_ungranted() {
        let caller = Uuid::new_v4();
        let db = fresh_db().await;
        let granted = seed_dataset(&db, "granted", caller).await;
        let ungranted = seed_dataset(&db, "ungranted", Uuid::new_v4()).await;

        let acl = Arc::new(cognee_test_utils::MockAclDb::new());
        acl.grant_permission(caller, granted.id, "read")
            .await
            .expect("grant");

        let mut registry = SearchTypeRegistry::new();
        registry.register(Arc::new(FakeChunksRetriever));
        let orchestrator = super::SearchOrchestrator::new(registry)
            .with_dataset_resolver(db as Arc<dyn IngestDb>)
            .with_acl_db(acl as Arc<dyn AclDb>);

        let unknown_err = orchestrator
            .search(&SearchRequest {
                dataset_ids: Some(vec![granted.id, Uuid::new_v4()]),
                user_id: Some(caller),
                tenant_id: None,
                ..dataset_request_template()
            })
            .await
            .expect_err("unknown id must error");
        let ungranted_err = orchestrator
            .search(&SearchRequest {
                dataset_ids: Some(vec![granted.id, ungranted.id]),
                user_id: Some(caller),
                tenant_id: None,
                ..dataset_request_template()
            })
            .await
            .expect_err("ungranted id must error");

        let SearchError::PermissionDenied(unknown_msg) = unknown_err else {
            panic!("unknown id: expected PermissionDenied, got {unknown_err:?}");
        };
        let SearchError::PermissionDenied(ungranted_msg) = ungranted_err else {
            panic!("ungranted id: expected PermissionDenied, got {ungranted_err:?}");
        };
        assert_eq!(
            unknown_msg, ungranted_msg,
            "the caller-visible error must not reveal whether the id exists"
        );
    }

    /// Scenario: an ACL is wired but no `dataset_resolver` is; the caller
    /// asks for an id it holds no `read` grant on.
    /// Expected: `PermissionDenied`. The ACL path needs no metadata DB, and
    /// the "nothing wired → pass through" leniency must not apply when an
    /// ACL alone is present.
    #[tokio::test]
    async fn acl_alone_authorizes_without_a_dataset_resolver() {
        let caller = Uuid::new_v4();
        let granted = Uuid::new_v4();
        let acl = Arc::new(cognee_test_utils::MockAclDb::new());
        acl.grant_permission(caller, granted, "read")
            .await
            .expect("grant");

        let mut registry = SearchTypeRegistry::new();
        registry.register(Arc::new(FakeChunksRetriever));
        // Intentionally no .with_dataset_resolver(...).
        let orchestrator =
            super::SearchOrchestrator::new(registry).with_acl_db(acl as Arc<dyn AclDb>);

        let denied = orchestrator
            .search(&SearchRequest {
                dataset_ids: Some(vec![Uuid::new_v4()]),
                user_id: Some(caller),
                tenant_id: None,
                ..dataset_request_template()
            })
            .await
            .expect_err("ungranted id must be denied even without a resolver");
        assert!(
            matches!(denied, SearchError::PermissionDenied(_)),
            "got {denied:?}"
        );

        orchestrator
            .search(&SearchRequest {
                dataset_ids: Some(vec![granted]),
                user_id: Some(caller),
                tenant_id: None,
                ..dataset_request_template()
            })
            .await
            .expect("granted id must pass without a resolver");
    }

    /// Counts `get_context` / `get_completion` calls and serves one item per
    /// fixture dataset, so a test can tell whether retrieval ran at all and
    /// which datasets survived the scope filter.
    struct CountingFixtureRetriever {
        dataset_a: uuid::Uuid,
        dataset_b: uuid::Uuid,
        calls: std::sync::atomic::AtomicUsize,
    }

    #[async_trait]
    impl SearchRetriever for CountingFixtureRetriever {
        fn search_type(&self) -> SearchType {
            SearchType::Chunks
        }

        fn dataset_scoping(&self) -> crate::retrievers::DatasetScoping {
            // Fixture items carry `dataset_id`.
            crate::retrievers::DatasetScoping::Membership
        }

        async fn get_context(
            &self,
            query: &str,
            params: &SearchParams,
        ) -> Result<SearchContext, SearchError> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            ResolutionFixtureRetriever {
                dataset_a: self.dataset_a,
                dataset_b: self.dataset_b,
            }
            .get_context(query, params)
            .await
        }

        async fn get_completion(
            &self,
            _query: &str,
            context: Option<SearchContext>,
            _session: &SessionContext,
            _params: &SearchParams,
        ) -> Result<SearchOutput, SearchError> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(SearchOutput::Items(context.unwrap_or_default()))
        }
    }

    fn item_texts(output: &SearchOutput) -> Vec<String> {
        match output {
            SearchOutput::Items(items) => items
                .iter()
                .filter_map(|item| item.payload["text"].as_str().map(str::to_string))
                .collect(),
            other => panic!("expected Items, got {other:?}"),
        }
    }

    /// SDK-687. Scenario: an ACL is wired; the caller may read dataset A
    /// (shared with it, not owned) but not dataset B; the request names no
    /// dataset — `None`, or empty lists, in every combination.
    /// Expected: the search is scoped to the readable set, exactly as Python's
    /// ACL mode `authorized_search(dataset_ids=None)` fans out over
    /// `get_all_user_permission_datasets(user, "read")`. B's item never
    /// reaches the result, the context map, or the completion's context.
    /// Before the fix this request skipped authorization entirely and
    /// returned B's item too.
    #[tokio::test]
    async fn per_dataset_acl_unfiltered_search_is_scoped_to_readable_datasets() {
        let caller = Uuid::new_v4();
        let dataset_a = Uuid::new_v4();
        let dataset_b = Uuid::new_v4();
        let acl = Arc::new(cognee_test_utils::MockAclDb::new());
        acl.grant_permission(caller, dataset_a, "read")
            .await
            .expect("grant");
        // B is readable by someone else, so it exists in the ACL.
        acl.grant_permission(Uuid::new_v4(), dataset_b, "read")
            .await
            .expect("grant");

        let mut registry = SearchTypeRegistry::new();
        registry.register(Arc::new(ResolutionFixtureRetriever {
            dataset_a,
            dataset_b,
        }));
        let orchestrator = super::SearchOrchestrator::new(registry)
            .with_per_dataset_storage(true)
            .with_acl_db(acl as Arc<dyn AclDb>);

        let no_filter = [
            (None, None),
            (Some(vec![]), None),
            (None, Some(vec![])),
            (Some(vec![]), Some(vec![])),
        ];
        for (dataset_ids, datasets) in no_filter {
            for only_context in [true, false] {
                let label = format!(
                    "dataset_ids={dataset_ids:?} datasets={datasets:?} only_context={only_context}"
                );
                let response = orchestrator
                    .search(&SearchRequest {
                        dataset_ids: dataset_ids.clone(),
                        datasets: datasets.clone(),
                        user_id: Some(caller),
                        only_context: Some(only_context),
                        verbose: Some(true),
                        ..dataset_request_template()
                    })
                    .await
                    .unwrap_or_else(|e| panic!("{label}: {e:?}"));

                assert_eq!(
                    item_texts(&response.result),
                    vec!["A context".to_string()],
                    "{label}: only the readable dataset's item may be returned"
                );
                assert_eq!(
                    response.datasets,
                    Some(vec![dataset_a]),
                    "{label}: the scope is the readable set"
                );
                let context_map = response.context.expect("scoped context map");
                assert!(context_map.contains_key(&dataset_a.to_string()), "{label}");
                assert!(
                    !context_map.contains_key(&dataset_b.to_string()),
                    "{label}: an unreadable dataset must not appear"
                );
                assert!(
                    context_map
                        .values()
                        .flatten()
                        .all(|item| item.payload["text"] != "B context"),
                    "{label}: B's item must not leak into any bucket"
                );
            }
        }
    }

    /// SDK-687. Scenario: an ACL is wired; the caller may read datasets A and
    /// B, the request names no dataset, and the completion path runs.
    /// Expected: the completion sees both readable datasets' items in the
    /// retriever's order — a derived scope has no "first requested dataset"
    /// to narrow to.
    #[tokio::test]
    async fn per_dataset_acl_unfiltered_completion_draws_on_every_readable_dataset() {
        let caller = Uuid::new_v4();
        let dataset_a = Uuid::new_v4();
        let dataset_b = Uuid::new_v4();
        let acl = Arc::new(cognee_test_utils::MockAclDb::new());
        for dataset in [dataset_a, dataset_b] {
            acl.grant_permission(caller, dataset, "read")
                .await
                .expect("grant");
        }

        let mut registry = SearchTypeRegistry::new();
        registry.register(Arc::new(ResolutionFixtureRetriever {
            dataset_a,
            dataset_b,
        }));
        let orchestrator = super::SearchOrchestrator::new(registry)
            .with_per_dataset_storage(true)
            .with_acl_db(acl as Arc<dyn AclDb>);

        let response = orchestrator
            .search(&SearchRequest {
                user_id: Some(caller),
                only_context: Some(false),
                ..dataset_request_template()
            })
            .await
            .expect("search");
        // One answer per readable dataset, in the readable set's (id) order.
        let mut texts = item_texts(&response.result);
        texts.sort();
        assert_eq!(
            texts,
            vec!["A context".to_string(), "B context".to_string()]
        );
    }

    /// SDK-687. Scenario: an ACL is wired and the caller may read no dataset;
    /// the request names none.
    /// Expected: an empty result and no error, without running the retriever
    /// at all — Python's `search_in_datasets_context` gathers zero
    /// per-dataset tasks and returns `[]`.
    #[tokio::test]
    async fn per_dataset_acl_unfiltered_search_with_nothing_readable_is_empty() {
        let caller = Uuid::new_v4();
        let acl = Arc::new(cognee_test_utils::MockAclDb::new());
        // Someone else's grant: the ACL is not empty, the caller's set is.
        acl.grant_permission(Uuid::new_v4(), Uuid::new_v4(), "read")
            .await
            .expect("grant");

        let retriever = Arc::new(CountingFixtureRetriever {
            dataset_a: Uuid::new_v4(),
            dataset_b: Uuid::new_v4(),
            calls: std::sync::atomic::AtomicUsize::new(0),
        });
        let mut registry = SearchTypeRegistry::new();
        registry.register(Arc::clone(&retriever) as Arc<dyn SearchRetriever>);
        let orchestrator = super::SearchOrchestrator::new(registry)
            .with_per_dataset_storage(true)
            .with_acl_db(acl as Arc<dyn AclDb>);

        for only_context in [true, false] {
            let response = orchestrator
                .search(&SearchRequest {
                    user_id: Some(caller),
                    only_context: Some(only_context),
                    ..dataset_request_template()
                })
                .await
                .expect("nothing readable is an empty result, not an error");
            assert!(item_texts(&response.result).is_empty());
            assert!(response.context.is_none());
            assert_eq!(response.datasets, Some(vec![]));
        }
        assert_eq!(
            retriever.calls.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "the retriever must not run when the caller may read nothing"
        );
    }

    /// SDK-687. Scenario: an ACL is wired and the request names no dataset
    /// and no caller.
    /// Expected: `InvalidInput` — with an ACL the readable set depends on the
    /// caller, and an unknown caller must not fall back to an unscoped search.
    #[tokio::test]
    async fn per_dataset_acl_unfiltered_search_without_user_id_is_invalid_input() {
        let mut registry = SearchTypeRegistry::new();
        registry.register(Arc::new(FakeChunksRetriever));
        let orchestrator = super::SearchOrchestrator::new(registry)
            .with_per_dataset_storage(true)
            .with_acl_db(Arc::new(cognee_test_utils::MockAclDb::new()) as Arc<dyn AclDb>);

        let err = orchestrator
            .search(&dataset_request_template())
            .await
            .expect_err("must error");
        assert!(matches!(err, SearchError::InvalidInput(_)), "got {err:?}");
    }

    /// A retriever left at the default `DatasetScoping::Unsupported`, or
    /// declaring `NotDatasetData`, serving one item without any dataset
    /// membership.
    struct ScopingFixtureRetriever {
        scoping: crate::retrievers::DatasetScoping,
        calls: std::sync::atomic::AtomicUsize,
    }

    #[async_trait]
    impl SearchRetriever for ScopingFixtureRetriever {
        fn search_type(&self) -> SearchType {
            SearchType::Temporal
        }

        fn dataset_scoping(&self) -> crate::retrievers::DatasetScoping {
            self.scoping
        }

        async fn get_context(
            &self,
            _query: &str,
            _params: &SearchParams,
        ) -> Result<SearchContext, SearchError> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(vec![crate::types::SearchItem {
                id: None,
                score: Some(0.5),
                payload: json!({ "text": "no membership" }),
            }])
        }

        async fn get_completion(
            &self,
            query: &str,
            context: Option<SearchContext>,
            _session: &SessionContext,
            params: &SearchParams,
        ) -> Result<SearchOutput, SearchError> {
            let context = match context {
                Some(context) => context,
                None => self.get_context(query, params).await?,
            };
            Ok(SearchOutput::Items(context))
        }
    }

    fn scoping_orchestrator(
        scoping: crate::retrievers::DatasetScoping,
        acl: Option<Arc<dyn AclDb>>,
    ) -> (super::SearchOrchestrator, Arc<ScopingFixtureRetriever>) {
        let retriever = Arc::new(ScopingFixtureRetriever {
            scoping,
            calls: std::sync::atomic::AtomicUsize::new(0),
        });
        let mut registry = SearchTypeRegistry::new();
        registry.register(Arc::clone(&retriever) as Arc<dyn SearchRetriever>);
        let mut orchestrator = super::SearchOrchestrator::new(registry);
        if let Some(acl) = acl {
            orchestrator = orchestrator.with_acl_db(acl);
        }
        (orchestrator, retriever)
    }

    /// A type whose results carry no dataset membership (temporal, Cypher,
    /// lexical, …) is no longer refused under an ACL: nothing is filtered by
    /// membership any more. Over the shared store it runs once, unscoped;
    /// under per-dataset storage once per dataset, in that dataset's scope.
    #[tokio::test]
    async fn an_unscopable_type_runs_under_an_acl() {
        let caller = Uuid::new_v4();
        let readable = Uuid::new_v4();
        for per_dataset in [false, true] {
            let acl = Arc::new(cognee_test_utils::MockAclDb::new());
            acl.grant_permission(caller, readable, "read")
                .await
                .expect("grant");
            let (orchestrator, retriever) = scoping_orchestrator(
                crate::retrievers::DatasetScoping::Unsupported,
                Some(acl as Arc<dyn AclDb>),
            );
            let orchestrator = orchestrator.with_per_dataset_storage(per_dataset);
            for dataset_ids in [None, Some(vec![readable])] {
                let response = orchestrator
                    .search(&SearchRequest {
                        search_type: SearchType::Temporal,
                        dataset_ids: dataset_ids.clone(),
                        user_id: Some(caller),
                        only_context: Some(false),
                        ..dataset_request_template()
                    })
                    .await
                    .expect("no type is refused");
                assert_eq!(
                    item_texts(&response.result),
                    vec!["no membership".to_string()],
                    "per_dataset={per_dataset} dataset_ids={dataset_ids:?}"
                );
            }
            assert!(retriever.calls.load(std::sync::atomic::Ordering::SeqCst) > 0);
            assert!(!orchestrator.refuses_dataset_scope(SearchType::Temporal));
        }
    }

    /// The same unscopable type without an ACL: unchanged, unscoped.
    #[tokio::test]
    async fn without_acl_an_unscopable_type_still_runs_unscoped() {
        let (orchestrator, _retriever) =
            scoping_orchestrator(crate::retrievers::DatasetScoping::Unsupported, None);
        let response = orchestrator
            .search(&SearchRequest {
                search_type: SearchType::Temporal,
                only_context: Some(false),
                ..dataset_request_template()
            })
            .await
            .expect("no ACL, no scope");
        assert_eq!(
            item_texts(&response.result),
            vec!["no membership".to_string()]
        );
    }

    /// A type whose results are not dataset data (feedback) is neither
    /// scoped nor refused under ACL: its one item survives.
    #[tokio::test]
    async fn acl_wired_search_of_non_dataset_results_is_not_scoped() {
        let caller = Uuid::new_v4();
        let acl = Arc::new(cognee_test_utils::MockAclDb::new());
        acl.grant_permission(caller, Uuid::new_v4(), "read")
            .await
            .expect("grant");
        let (orchestrator, _retriever) = scoping_orchestrator(
            crate::retrievers::DatasetScoping::NotDatasetData,
            Some(acl as Arc<dyn AclDb>),
        );
        let response = orchestrator
            .search(&SearchRequest {
                search_type: SearchType::Temporal,
                user_id: Some(caller),
                only_context: Some(false),
                ..dataset_request_template()
            })
            .await
            .expect("feedback-like results are not scoped");
        assert_eq!(
            item_texts(&response.result),
            vec!["no membership".to_string()]
        );
    }

    /// `dataset_scoping` reports the registered retriever's scoping (`None`
    /// for an unregistered type), and `refuses_dataset_scope` is `false` for
    /// every scoping, with or without an ACL: no search type is refused.
    #[tokio::test]
    async fn no_search_type_is_refused() {
        use crate::retrievers::DatasetScoping as S;
        for scoping in [S::Membership, S::NotDatasetData, S::Unsupported] {
            for with_acl in [false, true] {
                let acl = with_acl
                    .then(|| Arc::new(cognee_test_utils::MockAclDb::new()) as Arc<dyn AclDb>);
                let (orchestrator, _retriever) = scoping_orchestrator(scoping, acl);
                assert_eq!(
                    orchestrator.dataset_scoping(SearchType::Temporal),
                    Some(scoping)
                );
                assert_eq!(orchestrator.dataset_scoping(SearchType::Cypher), None);
                assert!(!orchestrator.refuses_dataset_scope(SearchType::Temporal));
                assert!(!orchestrator.refuses_dataset_scope(SearchType::Cypher));
            }
        }
    }

    /// SDK-689. Scenario: an ACL is wired; the caller holds `read` on three
    /// datasets — one in tenant A, one in tenant B, one with no tenant — and
    /// searches as a member of tenant A.
    /// Expected: only tenant A's dataset is readable: the unfiltered scope
    /// holds it alone, and an explicit id from tenant B or from no tenant is
    /// `PermissionDenied`. With no tenant on the request only the tenant-less
    /// dataset is readable. Python keeps `dataset.tenant_id ==
    /// user.tenant_id` (`get_all_user_permission_datasets.py:49-53@37f788bd2`); the
    /// grant listing alone spans every tenant the user belongs to.
    #[tokio::test]
    async fn acl_readable_set_is_limited_to_the_callers_tenant() {
        let caller = Uuid::new_v4();
        let tenant_a = Uuid::new_v4();
        let tenant_b = Uuid::new_v4();
        let in_a = Uuid::new_v4();
        let in_b = Uuid::new_v4();
        let no_tenant = Uuid::new_v4();
        let acl = Arc::new(cognee_test_utils::MockAclDb::new());
        for dataset in [in_a, in_b, no_tenant] {
            acl.grant_permission(caller, dataset, "read")
                .await
                .expect("grant");
        }
        acl.set_dataset_tenant(in_a, tenant_a);
        acl.set_dataset_tenant(in_b, tenant_b);

        let mut registry = SearchTypeRegistry::new();
        registry.register(Arc::new(ResolutionFixtureRetriever {
            dataset_a: in_a,
            dataset_b: in_b,
        }));
        let orchestrator = super::SearchOrchestrator::new(registry)
            .with_per_dataset_storage(true)
            .with_acl_db(acl as Arc<dyn AclDb>);

        let response = orchestrator
            .search(&SearchRequest {
                user_id: Some(caller),
                tenant_id: Some(tenant_a),
                ..dataset_request_template()
            })
            .await
            .expect("unfiltered");
        assert_eq!(response.datasets, Some(vec![in_a]));
        assert_eq!(item_texts(&response.result), vec!["A context".to_string()]);

        for foreign in [in_b, no_tenant] {
            let err = orchestrator
                .search(&SearchRequest {
                    dataset_ids: Some(vec![foreign]),
                    user_id: Some(caller),
                    tenant_id: Some(tenant_a),
                    ..dataset_request_template()
                })
                .await
                .expect_err("a dataset outside the caller's tenant must be denied");
            assert!(matches!(err, SearchError::PermissionDenied(_)), "{err:?}");
        }

        let response = orchestrator
            .search(&SearchRequest {
                user_id: Some(caller),
                tenant_id: None,
                ..dataset_request_template()
            })
            .await
            .expect("unfiltered, no tenant");
        assert_eq!(response.datasets, Some(vec![no_tenant]));
    }

    /// An explicit two-dataset filter, with and without combined context, on
    /// the completion path. Under per-dataset storage the answer draws on both
    /// datasets, each from its own store, in request order (Python's
    /// per-dataset results); over the shared store the retriever runs once,
    /// unscoped, and answers from everything it holds in its own ranking.
    #[tokio::test]
    async fn explicit_multi_dataset_scope_answers_from_all_datasets() {
        let dataset_a = Uuid::new_v4();
        let dataset_b = Uuid::new_v4();
        for per_dataset in [true, false] {
            let mut registry = SearchTypeRegistry::new();
            registry.register(Arc::new(ResolutionFixtureRetriever {
                dataset_a,
                dataset_b,
            }));
            let orchestrator =
                super::SearchOrchestrator::new(registry).with_per_dataset_storage(per_dataset);
            for combined in [false, true] {
                let response = orchestrator
                    .search(&SearchRequest {
                        dataset_ids: Some(vec![dataset_b, dataset_a]),
                        only_context: Some(false),
                        use_combined_context: Some(combined),
                        ..dataset_request_template()
                    })
                    .await
                    .expect("search");
                let expected = if per_dataset {
                    vec!["B context".to_string(), "A context".to_string()]
                } else {
                    vec!["A context".to_string(), "B context".to_string()]
                };
                assert_eq!(
                    item_texts(&response.result),
                    expected,
                    "per_dataset={per_dataset} combined={combined}"
                );
            }
        }
    }

    /// SDK-687 guard. Scenario: no ACL is wired — with and without the
    /// ownership resolver — and the request names no dataset; the caller owns
    /// neither fixture dataset.
    /// Expected: unchanged, unscoped behaviour: every item the retriever
    /// returns, no per-dataset map. Python's non-ACL mode runs the retriever
    /// once over the shared store; scoping here would diverge from it.
    #[tokio::test]
    async fn no_acl_unfiltered_search_stays_unscoped() {
        let caller = Uuid::new_v4();
        let dataset_a = Uuid::new_v4();
        let dataset_b = Uuid::new_v4();
        let db = fresh_db().await;

        let registry = || {
            let mut registry = SearchTypeRegistry::new();
            registry.register(Arc::new(ResolutionFixtureRetriever {
                dataset_a,
                dataset_b,
            }));
            registry
        };
        let orchestrators = [
            super::SearchOrchestrator::new(registry()),
            super::SearchOrchestrator::new(registry())
                .with_dataset_resolver(db as Arc<dyn IngestDb>),
        ];
        for orchestrator in orchestrators {
            assert!(!orchestrator.has_acl_db());
            for user_id in [None, Some(caller)] {
                let response = orchestrator
                    .search(&SearchRequest {
                        user_id,
                        verbose: Some(true),
                        ..dataset_request_template()
                    })
                    .await
                    .expect("an unfiltered search without an ACL must not error");
                assert_eq!(
                    item_texts(&response.result),
                    vec!["A context".to_string(), "B context".to_string()]
                );
                assert_eq!(response.datasets, None);
                let context_map = response.context.expect("default context");
                assert_eq!(
                    context_map.keys().collect::<Vec<_>>(),
                    vec![CONTEXT_LABEL_DEFAULT]
                );
            }
        }
    }

    /// Scenario: `dataset_ids: Some(vec![])` alongside a real name.
    /// Expected: the empty list means "no id filter" (Python:
    /// `dataset_ids or None`), so the name resolves and scopes the search;
    /// it is not treated as "match nothing" and it is not owner-checked.
    #[tokio::test]
    async fn empty_dataset_ids_fall_back_to_dataset_names() {
        let owner = Uuid::new_v4();
        let db = fresh_db().await;
        let dataset = seed_dataset(&db, "real", owner).await;
        let other = Uuid::new_v4();

        let mut registry = SearchTypeRegistry::new();
        registry.register(Arc::new(ResolutionFixtureRetriever {
            dataset_a: dataset.id,
            dataset_b: other,
        }));
        let orchestrator = super::SearchOrchestrator::new(registry)
            .with_per_dataset_storage(true)
            .with_dataset_resolver(db as Arc<dyn IngestDb>);

        let request = SearchRequest {
            datasets: Some(vec!["real".into()]),
            dataset_ids: Some(vec![]),
            user_id: Some(owner),
            tenant_id: None,
            ..dataset_request_template()
        };

        let response = orchestrator
            .search(&request)
            .await
            .expect("empty dataset_ids must not block name resolution");
        let context_map = response.context.expect("scoped context map");
        assert!(context_map.contains_key(&dataset.id.to_string()));
        assert!(!context_map.contains_key(&other.to_string()));
    }

    /// Scenario: caller passes `datasets` (names) but the orchestrator
    /// was constructed without a `dataset_resolver`.
    /// Expected: the orchestrator returns
    /// `SearchError::InvalidInput` instead of silently ignoring the
    /// filter. The original bug (see
    /// `docs/bug-search-dataset-name-filter-ignored.md`) was that the
    /// names were dropped on the floor and the search returned every
    /// dataset — this test ensures any future refactor that loses the
    /// resolver wiring fails loudly.
    /// Verification: build an orchestrator with no resolver, send a
    /// request with a non-empty `datasets` vec and a `user_id`, assert
    /// the error is `InvalidInput`.
    #[tokio::test]
    async fn errors_when_dataset_names_supplied_without_resolver() {
        let mut registry = SearchTypeRegistry::new();
        registry.register(Arc::new(FakeChunksRetriever));
        let orchestrator = super::SearchOrchestrator::new(registry);

        let request = SearchRequest {
            datasets: Some(vec!["whatever".into()]),
            user_id: Some(Uuid::new_v4()),
            tenant_id: None,
            ..dataset_request_template()
        };

        let err = orchestrator.search(&request).await.expect_err("must error");
        assert!(matches!(err, SearchError::InvalidInput(_)), "got {err:?}");
    }

    /// Scenario: caller passes `datasets` (names) but `user_id` is
    /// `None`. The metadata lookup needs an owner to be owner-scoped, so
    /// without a `user_id` the orchestrator cannot determine which
    /// user's namespace to look the names up in.
    /// Expected: `SearchError::InvalidInput`. The orchestrator must NOT
    /// fall back to a default owner or run an unscoped lookup, since
    /// either would silently break the per-user isolation that the
    /// owner-scoping test above relies on.
    /// Verification: send a request with `datasets` set and
    /// `user_id: None`, assert the error variant is `InvalidInput`.
    #[tokio::test]
    async fn errors_when_dataset_names_supplied_without_user_id() {
        let db = fresh_db().await;
        let mut registry = SearchTypeRegistry::new();
        registry.register(Arc::new(FakeChunksRetriever));
        let orchestrator =
            super::SearchOrchestrator::new(registry).with_dataset_resolver(db as Arc<dyn IngestDb>);

        let request = SearchRequest {
            datasets: Some(vec!["whatever".into()]),
            user_id: None,
            tenant_id: None,
            ..dataset_request_template()
        };

        let err = orchestrator.search(&request).await.expect_err("must error");
        assert!(matches!(err, SearchError::InvalidInput(_)), "got {err:?}");
    }

    #[tokio::test]
    async fn returns_error_for_unknown_community_retriever_name() {
        let registry = SearchTypeRegistry::new();
        let orchestrator = super::SearchOrchestrator::new(registry);

        let request = SearchRequest {
            query_text: "hello".to_string(),
            search_type: SearchType::Chunks,
            top_k: Some(3),
            datasets: None,
            dataset_ids: None,
            system_prompt: None,
            system_prompt_path: None,
            only_context: Some(false),
            use_combined_context: Some(false),
            session_id: None,
            node_type: None,
            node_name: None,
            node_name_filter_operator: None,
            wide_search_top_k: None,
            triplet_distance_penalty: None,
            user_id: None,
            tenant_id: None,
            verbose: None,
            feedback_influence: None,
            retriever_specific_config: None,
            response_schema: None,
            custom_search_type: Some("nonexistent".to_string()),
            auto_feedback_detection: None,
            neighborhood_depth: None,
            neighborhood_seed_top_k: None,
            include_references: false,
            code_query: None,
        };

        let result = orchestrator.search(&request).await;
        assert!(
            result.is_err(),
            "expected error for unknown community retriever"
        );
        let err = result.unwrap_err();
        assert!(
            matches!(err, SearchError::InvalidInput(_)),
            "expected InvalidInput error, got: {err:?}"
        );
    }

    // ---- build_used_graph_element_ids extractor tests --------------------
    //
    // These call the private extractor directly with hand-built context
    // fixtures. They pin the Rust port of Python's
    // `extract_context_object_ids` (hybrid/context.py:42-75): hybrid items
    // contribute graph node ids and their entity edges' `edge_object_id`s,
    // facts are excluded, and the graph-traversal path
    // (source_id/target_id/edge_object_id, Python's `extract_from_edges`) is
    // folded in side by side.

    fn item(payload: serde_json::Value) -> crate::types::SearchItem {
        crate::types::SearchItem {
            id: None,
            score: None,
            payload,
        }
    }

    #[test]
    fn used_ids_hybrid_chunk_only_populates_node_ids() {
        let context = vec![item(
            json!({ "kind": "chunk", "id": "chunk-1", "text": "t" }),
        )];
        let ids = super::build_used_graph_element_ids(SearchType::GraphCompletion, Some(&context))
            .expect("chunk id should yield Some");
        assert_eq!(ids.node_ids, vec!["chunk-1".to_string()]);
        assert!(ids.edge_ids.is_empty(), "a chunk is no edge");
    }

    #[test]
    fn used_ids_hybrid_entity_with_edges_collects_endpoints_deduped() {
        let context = vec![item(json!({
            "kind": "entity",
            "id": "entity-1",
            "name": "Alice",
            "edges": [
                { "source_id": "entity-1", "target_id": "acme-id",
                  "edge_object_id": "edge-acme" },
                { "source_id": "entity-1", "target_id": "tennis-id",
                  "edge_object_id": "edge-tennis" },
                { "source_id": "entity-1", "target_id": "acme-id",
                  "edge_object_id": "edge-acme" }
            ]
        }))];
        let ids = super::build_used_graph_element_ids(SearchType::GraphCompletion, Some(&context))
            .expect("entity ids should yield Some");
        // entity id + both endpoints, entity-1 deduped despite three mentions.
        assert_eq!(
            ids.node_ids,
            vec![
                "acme-id".to_string(),
                "entity-1".to_string(),
                "tennis-id".to_string()
            ]
        );
        // Each rendered edge's object id, deduplicated (Python `hybrid/context.py`).
        assert_eq!(
            ids.edge_ids,
            vec!["edge-acme".to_string(), "edge-tennis".to_string()]
        );
    }

    #[test]
    fn used_ids_hybrid_fact_contributes_nothing() {
        let context = vec![item(json!({
            "kind": "fact",
            "id": "fact-1",
            "text": "Acme acquired Initech."
        }))];
        // A fact-only batch yields no node ids and no edge ids -> None.
        assert!(
            super::build_used_graph_element_ids(SearchType::GraphCompletion, Some(&context))
                .is_none()
        );
    }

    #[test]
    fn used_ids_mixed_graph_traversal_and_hybrid_entity() {
        let context = vec![
            // Graph-traversal item: source/target -> node_ids,
            // edge_object_id -> edge_ids.
            item(json!({
                "source_id": "gt-src",
                "target_id": "gt-tgt",
                "edge_object_id": "gt-edge"
            })),
            // The `edge_id` key nothing sets any more is not read.
            item(json!({"source_id": "gt-src", "edge_id": "stale"})),
            // Hybrid entity item without an edge object id: node ids only.
            item(json!({
                "kind": "entity",
                "id": "entity-1",
                "name": "Alice",
                "edges": [ { "source_id": "entity-1", "target_id": "acme-id" } ]
            })),
        ];
        let ids = super::build_used_graph_element_ids(SearchType::GraphCompletion, Some(&context))
            .expect("mixed batch should yield Some");
        assert_eq!(
            ids.node_ids,
            vec![
                "acme-id".to_string(),
                "entity-1".to_string(),
                "gt-src".to_string(),
                "gt-tgt".to_string()
            ]
        );
        // edge_ids contains ONLY the graph-traversal item's edge_object_id.
        assert_eq!(ids.edge_ids, vec!["gt-edge".to_string()]);
    }

    /// Python `CompletionRetriever.extract_context_object_ids`: a RAG
    /// completion records its chunks' ids (`payload["id"]`, else `id`) so
    /// `prefers` edges and feedback weights can reach chunks; other types
    /// never take a bare item id.
    #[test]
    fn used_ids_record_rag_chunks() {
        let chunk_id = Uuid::new_v4();
        let context = vec![
            crate::types::SearchItem {
                id: None,
                score: Some(0.1),
                payload: json!({"id": "chunk-a", "text": "Alice likes tea."}),
            },
            crate::types::SearchItem {
                id: Some(chunk_id),
                score: Some(0.2),
                payload: json!({"text": "Bob likes coffee."}),
            },
        ];
        let ids = super::build_used_graph_element_ids(SearchType::RagCompletion, Some(&context))
            .expect("chunk ids");
        let mut expected = vec!["chunk-a".to_string(), chunk_id.to_string()];
        expected.sort();
        assert_eq!(ids.node_ids, expected);
        assert!(ids.edge_ids.is_empty());
        assert!(
            super::build_used_graph_element_ids(SearchType::GraphCompletion, Some(&context))
                .is_none()
        );
    }

    #[test]
    fn used_ids_empty_and_none_return_none() {
        assert!(super::build_used_graph_element_ids(SearchType::GraphCompletion, None).is_none());
        assert!(
            super::build_used_graph_element_ids(SearchType::GraphCompletion, Some(&[])).is_none()
        );
    }

    // ── Access tracking on the default completion path ───────────────────

    /// A completion retriever whose context points at one `Data` row.
    /// Counts `get_context` calls and records whether `get_completion` was
    /// handed a context.
    struct AccessTrackingRetriever {
        search_type: SearchType,
        data_id: Uuid,
        context_fetches: std::sync::atomic::AtomicUsize,
        completion_got_context: std::sync::atomic::AtomicBool,
    }

    impl AccessTrackingRetriever {
        fn new(search_type: SearchType, data_id: Uuid) -> Self {
            Self {
                search_type,
                data_id,
                context_fetches: std::sync::atomic::AtomicUsize::new(0),
                completion_got_context: std::sync::atomic::AtomicBool::new(false),
            }
        }
    }

    #[async_trait]
    impl SearchRetriever for AccessTrackingRetriever {
        fn search_type(&self) -> SearchType {
            self.search_type
        }

        async fn get_context(
            &self,
            _query: &str,
            _params: &SearchParams,
        ) -> Result<SearchContext, SearchError> {
            self.context_fetches
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(vec![crate::types::SearchItem {
                id: None,
                score: Some(0.9),
                payload: json!({ "data_id": self.data_id.to_string(), "text": "t" }),
            }])
        }

        async fn get_completion(
            &self,
            _query: &str,
            context: Option<SearchContext>,
            _session: &SessionContext,
            _params: &SearchParams,
        ) -> Result<SearchOutput, SearchError> {
            self.completion_got_context
                .store(context.is_some(), std::sync::atomic::Ordering::SeqCst);
            Ok(SearchOutput::Text("answer".to_string()))
        }
    }

    async fn seed_data_row(db: &cognee_database::DatabaseConnection) -> Uuid {
        let id = Uuid::new_v4();
        let data = cognee_models::Data::builder(
            id,
            format!("data-{id}"),
            "file:///tmp/raw",
            "file:///tmp/raw",
            "txt",
            "text/plain",
            format!("hash-{id}"),
            Uuid::new_v4(),
        )
        .build();
        db_ops::data::create_data(db, data)
            .await
            .expect("seed data");
        id
    }

    /// A plain completion search — no `only_context`, no combined context, no
    /// dataset scope — the CLI's default `search`.
    fn default_completion_request(search_type: SearchType) -> SearchRequest {
        SearchRequest {
            search_type,
            only_context: Some(false),
            ..dataset_request_template()
        }
    }

    /// Scenario: `enable_last_accessed` is on and a plain completion search
    /// runs with no dataset scope, so the orchestrator does not fetch the
    /// context for scoping.
    /// Expected: the orchestrator still fetches the context once, hands it to
    /// `get_completion`, and updates `last_accessed` (Python tracks on every
    /// retrieval).
    #[tokio::test]
    async fn access_tracking_fires_on_default_completion_path() {
        let db = fresh_db().await;
        let data_id = seed_data_row(&db).await;
        let retriever = Arc::new(AccessTrackingRetriever::new(
            SearchType::GraphCompletion,
            data_id,
        ));
        let mut registry = SearchTypeRegistry::new();
        registry.register(retriever.clone());
        let orchestrator = super::SearchOrchestrator::new(registry)
            .with_dataset_resolver(db.clone() as Arc<dyn IngestDb>)
            .with_access_tracking();

        orchestrator
            .search(&default_completion_request(SearchType::GraphCompletion))
            .await
            .unwrap();

        let row = db_ops::data::get_data(&db, data_id).await.unwrap().unwrap();
        assert!(
            row.last_accessed.is_some(),
            "a default completion search must update last_accessed"
        );
        assert_eq!(
            retriever
                .context_fetches
                .load(std::sync::atomic::Ordering::SeqCst),
            1,
            "the context is fetched exactly once"
        );
        assert!(
            retriever
                .completion_got_context
                .load(std::sync::atomic::Ordering::SeqCst),
            "the fetched context is handed to get_completion, not refetched"
        );
    }

    /// Scenario: same search with `enable_last_accessed` off (the default).
    /// Expected: no prefetch and no write — the retriever fetches its own
    /// context as before.
    #[tokio::test]
    async fn default_completion_path_untouched_without_access_tracking() {
        let db = fresh_db().await;
        let data_id = seed_data_row(&db).await;
        let retriever = Arc::new(AccessTrackingRetriever::new(
            SearchType::GraphCompletion,
            data_id,
        ));
        let mut registry = SearchTypeRegistry::new();
        registry.register(retriever.clone());
        let orchestrator = super::SearchOrchestrator::new(registry)
            .with_dataset_resolver(db.clone() as Arc<dyn IngestDb>);

        orchestrator
            .search(&default_completion_request(SearchType::GraphCompletion))
            .await
            .unwrap();

        let row = db_ops::data::get_data(&db, data_id).await.unwrap().unwrap();
        assert!(row.last_accessed.is_none());
        assert_eq!(
            retriever
                .context_fetches
                .load(std::sync::atomic::Ordering::SeqCst),
            0
        );
        assert!(
            !retriever
                .completion_got_context
                .load(std::sync::atomic::Ordering::SeqCst)
        );
    }

    /// Scenario: `Feedback` search with tracking on. Its `get_context` is an
    /// LLM analysis of the message and carries no data ids.
    /// Expected: no prefetch, so tracking adds no LLM call.
    #[tokio::test]
    async fn access_tracking_does_not_prefetch_feedback_context() {
        let db = fresh_db().await;
        let data_id = seed_data_row(&db).await;
        let retriever = Arc::new(AccessTrackingRetriever::new(SearchType::Feedback, data_id));
        let mut registry = SearchTypeRegistry::new();
        registry.register(retriever.clone());
        let orchestrator = super::SearchOrchestrator::new(registry)
            .with_dataset_resolver(db.clone() as Arc<dyn IngestDb>)
            .with_access_tracking();

        orchestrator
            .search(&default_completion_request(SearchType::Feedback))
            .await
            .unwrap();

        assert_eq!(
            retriever
                .context_fetches
                .load(std::sync::atomic::Ordering::SeqCst),
            0
        );
    }

    struct FakeTypedRetriever {
        search_type: SearchType,
        unavailable_reason: Option<String>,
    }

    #[async_trait]
    impl SearchRetriever for FakeTypedRetriever {
        fn search_type(&self) -> SearchType {
            self.search_type
        }

        async fn get_context(
            &self,
            _query: &str,
            _params: &SearchParams,
        ) -> Result<SearchContext, SearchError> {
            Ok(vec![])
        }

        async fn get_completion(
            &self,
            _query: &str,
            _context: Option<SearchContext>,
            _session: &SessionContext,
            _params: &SearchParams,
        ) -> Result<SearchOutput, SearchError> {
            Ok(SearchOutput::Text(format!("{:?}", self.search_type)))
        }

        async fn unavailable_reason(&self) -> Option<String> {
            self.unavailable_reason.clone()
        }
    }

    fn hybrid_orchestrator(unavailable_reason: Option<&str>) -> super::SearchOrchestrator {
        let mut registry = SearchTypeRegistry::new();
        registry.register(Arc::new(FakeTypedRetriever {
            search_type: SearchType::HybridCompletion,
            unavailable_reason: unavailable_reason.map(str::to_string),
        }));
        registry.register(Arc::new(FakeTypedRetriever {
            search_type: SearchType::GraphCompletion,
            unavailable_reason: None,
        }));
        super::SearchOrchestrator::new(registry)
    }

    fn untyped_request(extra: &str) -> SearchRequest {
        serde_json::from_str(&format!(r#"{{"query_text": "q"{extra}}}"#)).unwrap()
    }

    #[tokio::test]
    async fn untyped_search_runs_hybrid() {
        let response = hybrid_orchestrator(None)
            .search(&untyped_request(""))
            .await
            .unwrap();
        assert_eq!(response.search_type, SearchType::HybridCompletion);
    }

    #[tokio::test]
    async fn unavailable_hybrid_falls_back_to_graph_completion() {
        let response = hybrid_orchestrator(Some("DocumentChunk_text collection missing"))
            .search(&untyped_request(""))
            .await
            .unwrap();
        assert_eq!(response.search_type, SearchType::GraphCompletion);
        assert!(matches!(response.result, SearchOutput::Text(ref t) if t == "GraphCompletion"));
    }

    #[tokio::test]
    async fn graph_only_filter_falls_back_to_graph_completion() {
        let response = hybrid_orchestrator(None)
            .search(&untyped_request(r#", "neighborhood_depth": 2"#))
            .await
            .unwrap();
        assert_eq!(response.search_type, SearchType::GraphCompletion);
    }

    /// Python's `cognee.search()` rejects a non-positive depth or seed count
    /// before any retriever runs, whatever the search type.
    #[tokio::test]
    async fn non_positive_neighborhood_params_are_rejected() {
        for (extra, expected) in [
            (
                r#", "neighborhood_depth": 0"#,
                "neighborhood_depth must be a positive integer.",
            ),
            (
                r#", "neighborhood_seed_top_k": 0"#,
                "neighborhood_seed_top_k must be a positive integer.",
            ),
        ] {
            let error = hybrid_orchestrator(None)
                .search(&untyped_request(extra))
                .await
                .unwrap_err();
            assert!(
                matches!(&error, SearchError::InvalidInput(message) if message == expected),
                "{extra}: got {error:?}"
            );
        }
    }

    #[tokio::test]
    async fn graph_only_knob_is_rejected_on_hybrid() {
        let error = hybrid_orchestrator(None)
            .search(&untyped_request(r#", "wide_search_top_k": 100"#))
            .await
            .unwrap_err();
        assert!(matches!(error, SearchError::InvalidHybridSearchConfig(_)));
    }

    /// A `response_schema` outside the supported subset is refused before
    /// any dataset is searched.
    #[tokio::test]
    async fn an_unsupported_response_schema_is_rejected_up_front() {
        let error = hybrid_orchestrator(None)
            .search(&untyped_request(
                r#", "response_schema": {"type": "object"}"#,
            ))
            .await
            .unwrap_err();
        assert!(
            matches!(&error, SearchError::InvalidResponseSchema(_)),
            "got {error:?}"
        );
        assert_eq!(
            error.to_string(),
            "response_schema: object schemas must declare non-empty 'properties'"
        );
    }
}
