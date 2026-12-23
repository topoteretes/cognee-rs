//! ComponentManager: lazy-initializing, shared component store.
//!
//! Construction logic lives in `cognee-components`; this type owns the
//! version-keyed cache and delegates each backend build to a
//! [`ComponentRegistry`]. Supply a custom registry via [`ComponentManager::with_registry`]
//! to plug in external adapter factories;
//! [`ComponentManager::new`] uses [`ComponentRegistry::with_builtins`].

use std::sync::{Arc, Mutex, PoisonError, Weak};

use async_trait::async_trait;
use tokio::sync::RwLock as TokioRwLock;
use tracing::instrument;

use cognee_components::{BackendBuildContext, ComponentRegistry, DatasetStorage};
use cognee_database::RelationalDb;
use cognee_embedding::EmbeddingEngine;
use cognee_graph::GraphDBTrait;
use cognee_llm::{Llm, Transcriber};
use cognee_storage::StorageTrait;
use cognee_vector::VectorDB;

use crate::config::{ConfigManager, Settings};
use crate::context::PipelineContext;
use crate::error::ComponentError;

mod engine_overrides;

/// Whether a teardown may call `close()` on state that surviving clones can
/// observe.
///
/// A store's `close()` mutates the object behind the `Arc` (an embedded graph
/// empties its inner handle, a pool flags itself closed), so it is visible to
/// every clone. The explicit teardown is entitled to that; the implicit one is
/// not, and closes a component only when the cache holds its last reference —
/// the case where nobody can tell the difference. See
/// [`ComponentManager::close`] and [`ComponentManager::release`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CloseSharedStores {
    Yes,
    No,
}

impl CloseSharedStores {
    /// Whether `component` may be closed under this policy.
    ///
    /// `strong_count == 1` means the reference passed in (already taken out of the
    /// cache) is the only one left, so a `close()` is unobservable. The count can
    /// only be raced *upwards* by a task that already holds a clone, and such a
    /// task is exactly the one we are protecting, so a stale-high count errs
    /// toward leaving the component open — the safe direction.
    fn may_close<T: ?Sized>(self, component: &Arc<T>) -> bool {
        self.may_close_with(Arc::strong_count(component))
    }

    /// [`Self::may_close`] for a holder that knows the strong count.
    fn may_close_with(self, strong_count: usize) -> bool {
        match self {
            CloseSharedStores::Yes => true,
            CloseSharedStores::No => strong_count == 1,
        }
    }
}

/// A cached graph or vector engine together with what it was built from.
///
/// A configuration version bump does not by itself rebuild a store: only a
/// change of the store's own inputs ([`ComponentRegistry::graph_store_fingerprint`]
/// / [`ComponentRegistry::vector_store_fingerprint`], or a different
/// per-dataset storage) does. See [`store_accessor`] for the whole policy.
///
/// **An option change on the same store applies when the store is next
/// opened.** Every embedded store (Ladybug, LanceDB, and any adapter that
/// claims its files through `cognee_utils::store_claim`) refuses a second
/// open of its files, so a new option for the store this slot holds open
/// (`graph.ladybug.max_db_size`, `vector.collection_dimensions`, ...) cannot
/// be applied by opening it again next to the open engine: it is recorded as
/// [`pending`](Self::pending) and takes effect after a `release()` /
/// `close()` lets the store go, or in a new handle. For that the adapter
/// reports the store it holds through `store_paths()`.
struct StoreSlot<T: ?Sized> {
    ver: u64,
    /// What `engine` was built from.
    fingerprint: String,
    /// A newer fingerprint that names the very store `engine` holds open (an
    /// option of the same file changed): it cannot be opened next to it, so
    /// it applies when the store is next opened — after a `release()` /
    /// `close()` that lets it go, or in a new handle.
    pending: Option<String>,
    engine: Arc<T>,
}

/// A graph or vector engine, for the paths both kinds share.
enum StoreEngine {
    Graph(Arc<dyn GraphDBTrait>),
    Vector(Arc<dyn VectorDB>),
}

impl StoreEngine {
    fn what(&self) -> &'static str {
        match self {
            StoreEngine::Graph(_) => "graph database",
            StoreEngine::Vector(_) => "vector database",
        }
    }

    fn strong_count(&self) -> usize {
        match self {
            StoreEngine::Graph(engine) => Arc::strong_count(engine),
            StoreEngine::Vector(engine) => Arc::strong_count(engine),
        }
    }

    fn store_paths(&self) -> Vec<std::path::PathBuf> {
        match self {
            StoreEngine::Graph(engine) => engine.store_paths(),
            StoreEngine::Vector(engine) => engine.store_paths(),
        }
    }

    fn downgrade(&self) -> WeakStore {
        match self {
            StoreEngine::Graph(engine) => WeakStore::Graph(Arc::downgrade(engine)),
            StoreEngine::Vector(engine) => WeakStore::Vector(Arc::downgrade(engine)),
        }
    }

    async fn close(&self) -> Result<(), String> {
        match self {
            StoreEngine::Graph(engine) => engine.close().await.map_err(|e| e.to_string()),
            StoreEngine::Vector(engine) => engine.close().await.map_err(|e| e.to_string()),
        }
    }
}

/// A [`StoreEngine`], held weakly.
enum WeakStore {
    Graph(Weak<dyn GraphDBTrait>),
    Vector(Weak<dyn VectorDB>),
}

impl WeakStore {
    fn upgrade(&self) -> Option<StoreEngine> {
        match self {
            WeakStore::Graph(engine) => engine.upgrade().map(StoreEngine::Graph),
            WeakStore::Vector(engine) => engine.upgrade().map(StoreEngine::Vector),
        }
    }

    fn is_alive(&self) -> bool {
        match self {
            WeakStore::Graph(engine) => engine.strong_count() > 0,
            WeakStore::Vector(engine) => engine.strong_count() > 0,
        }
    }
}

/// A store the manager let go of while an operation still held it, with what
/// it was built from (so the slot can take it back).
struct RetiredStore {
    fingerprint: String,
    engine: WeakStore,
}

/// Manages shared, lazily-initialized pipeline components.
///
/// Each component is created on first access and cached for subsequent calls.
/// When the underlying [`ConfigManager`]'s version advances (due to a setter
/// call), cached components are lazily re-created on the next access.
///
/// Backend construction is delegated to a [`ComponentRegistry`]; the cache
/// policy and the transcriber's bespoke `Option<Arc>` slot live here.
pub struct ComponentManager {
    config: ConfigManager,
    registry: ComponentRegistry,
    // Each cached component stores (version_at_creation, component_arc).
    // When the config version advances past the cached version, the
    // component is lazily re-created on next access.
    storage: TokioRwLock<Option<(u64, Arc<dyn StorageTrait>)>>,
    database: TokioRwLock<Option<(u64, Arc<dyn RelationalDb>)>>,
    // The embedded stores are keyed on what they are built from as well as on
    // the version: see [`StoreSlot`].
    graph_db: TokioRwLock<Option<StoreSlot<dyn GraphDBTrait>>>,
    vector_db: TokioRwLock<Option<StoreSlot<dyn VectorDB>>>,
    // Stores replaced (or torn down) while an operation still held them: not
    // kept alive, but still reachable, so `close()` checkpoints them and
    // `has_cached_components` reports them. See [`ComponentManager::retire`].
    retired: Mutex<Vec<RetiredStore>>,
    embedding_engine: TokioRwLock<Option<(u64, Arc<dyn EmbeddingEngine>)>>,
    llm: TokioRwLock<Option<(u64, Arc<dyn Llm>)>>,
    // Stores Option<Arc<dyn Transcriber>>: None when the provider does not
    // support transcription (e.g. litert). The outer Option<(ver, ...)> is
    // the version-keyed cache envelope.
    #[allow(clippy::type_complexity)]
    transcriber: TokioRwLock<Option<(u64, Option<Arc<dyn Transcriber>>)>>,
    // Per-dataset storage (`enable_access_control`), behind the routing graph
    // and vector engines; `None` inside when the flag is off.
    #[allow(clippy::type_complexity)]
    dataset_storage: TokioRwLock<Option<(u64, Option<Arc<DatasetStorage>>)>>,
    // Version-keyed cache of the lowered build context, so `Settings::backend_context`
    // (env reads + the Postgres credential-fallback warning) runs once per config
    // version instead of once per component (7×).
    context: TokioRwLock<Option<(u64, cognee_components::BackendBuildContext)>>,
    // The engines built for per-call `llm_config` / `embedding_config`
    // overrides, most recently used first.
    engine_overrides: engine_overrides::OverrideCache,
    // This manager's resolved `llm.api_key`, registered with product analytics
    // (hashed into `api_key_tracking_id`) for as long as the manager lives.
    // The configured key (env, config file or code), never a raw env read.
    telemetry_key: cognee_telemetry::LlmKeyRegistration,
}

impl ComponentManager {
    /// Construct with the OSS built-in registry
    /// ([`ComponentRegistry::with_builtins`]).
    pub fn new(config: ConfigManager) -> Self {
        Self::with_registry(config, ComponentRegistry::with_builtins())
    }

    /// Construct with an explicit registry. Use this to inject external adapter
    /// factories (register them on the registry before passing it in).
    ///
    /// The registry's config sections (see `ComponentRegistry::config_schema`)
    /// are added to `config`, so the settings of every registered factory,
    /// built-in or not, are settable through it. A collision between two
    /// sections is a programming error in the registering crates; it is logged
    /// and the colliding registry's sections are not added.
    pub fn with_registry(config: ConfigManager, registry: ComponentRegistry) -> Self {
        match registry.config_schema() {
            Ok(schema) => {
                if let Err(error) = config.extend_schema(&schema) {
                    tracing::error!(%error, "component config sections not registered");
                }
            }
            Err(error) => tracing::error!(%error, "component config sections not registered"),
        }
        let telemetry_key =
            cognee_telemetry::LlmKeyRegistration::new(Some(&config.read().llm().api_key));
        Self {
            config,
            registry,
            storage: TokioRwLock::new(None),
            database: TokioRwLock::new(None),
            graph_db: TokioRwLock::new(None),
            vector_db: TokioRwLock::new(None),
            retired: Mutex::new(Vec::new()),
            embedding_engine: TokioRwLock::new(None),
            llm: TokioRwLock::new(None),
            transcriber: TokioRwLock::new(None),
            dataset_storage: TokioRwLock::new(None),
            context: TokioRwLock::new(None),
            engine_overrides: engine_overrides::OverrideCache::default(),
            telemetry_key,
        }
    }

    /// Read-only snapshot of current settings.
    ///
    /// Returns a `RwLockReadGuard` that auto-derefs to `&Settings`.
    /// Most call sites that use `cm.settings().field_name` work unchanged.
    pub fn settings(&self) -> std::sync::RwLockReadGuard<'_, Settings> {
        self.config.read()
    }

    /// Access the underlying [`ConfigManager`] for runtime mutation.
    pub fn config(&self) -> &ConfigManager {
        &self.config
    }

    /// Delete the shared Ladybug graph store if it is an lbug 0.12-0.14 store
    /// no process has open (SDK-1694 O12), without opening it; with or
    /// without the override, since the prune discards it anyway.
    ///
    /// Such a store is refused before opening, so it cannot be opened to be
    /// wiped; `prune_system` with
    /// `graph` calls this before it builds the engines: the prune discards
    /// the graph anyway, and an embedded or mobile app may have no other way
    /// to reach the file. Only for the `ladybug` / `kuzu` providers and the
    /// shared store (`graph.file_path`, or `<system root>/graph`); per-dataset
    /// stores under `ENABLE_BACKEND_ACCESS_CONTROL` are not touched, and
    /// `prune_system` does not call this in that mode at all. Returns
    /// whether a store was removed; see [`cognee_graph::remove_legacy_store`].
    ///
    /// A store this process has open is left untouched (no descriptor is
    /// opened on it, which would drop lbug's file lock); one another process
    /// has open is an error. See [`cognee_graph::remove_legacy_store`].
    ///
    /// # Errors
    /// When the path cannot be resolved, another process holds the store, the
    /// path is a symbolic link to an lbug 0.14 store, or a file cannot be
    /// removed.
    #[cfg(feature = "ladybug")]
    pub fn remove_legacy_graph_store(&self) -> Result<bool, cognee_graph::GraphDBError> {
        let ctx = self.config.read().backend_context();
        if !matches!(ctx.graph_provider.as_str(), "ladybug" | "kuzu") {
            return Ok(false);
        }
        cognee_graph::remove_legacy_store(&cognee_components::ladybug_graph_path(&ctx))
    }

    /// Access the component registry (e.g. to inspect registered providers).
    pub fn registry(&self) -> &ComponentRegistry {
        &self.registry
    }

    /// Return the lowered build context for the current config version.
    ///
    /// Cached per config version: `Settings::backend_context` reads several env
    /// vars and may emit the Postgres credential-fallback warning, so building it
    /// once per version (rather than once per component) avoids duplicated work
    /// and duplicated warnings. The returned owned context is `Send`, so binding
    /// it to a local before an `.await` keeps the delegating futures `Send`.
    ///
    /// Fails when the configuration holds a value this build does not support
    /// ([`ConfigManager::check_supported`]: today an invalid
    /// `SESSION_SEARCH_MODE` recorded in `Settings::invalid_env`), so no component is ever
    /// built from such a configuration, whether or not the caller ran
    /// [`ConfigManager::check_strict`].
    async fn build_context(
        &self,
    ) -> Result<cognee_components::BackendBuildContext, ComponentError> {
        self.config
            .check_supported()
            .map_err(|e| ComponentError::Config(e.to_string()))?;
        let current_ver = self.config.version();
        {
            let guard = self.context.read().await;
            if let Some((ver, ctx)) = &*guard
                && *ver == current_ver
            {
                return Ok(ctx.clone());
            }
        }
        let mut guard = self.context.write().await;
        if let Some((ver, ctx)) = &*guard
            && *ver == current_ver
        {
            return Ok(ctx.clone());
        }
        // No `.await` between the config read and storing the result, so the
        // (non-`Send`) settings guard never crosses an await point.
        let ctx = self.lower();
        *guard = Some((current_ver, ctx.clone()));
        Ok(ctx)
    }

    /// Lower the current settings into a build context, with the keyless
    /// embedding switch applied. The one place a context is lowered: callers
    /// cache the result per config version.
    fn lower(&self) -> cognee_components::BackendBuildContext {
        let settings = self.config.read();
        // The configuration changed (or this is the first build): keep the
        // key reported by product analytics in step with it.
        self.telemetry_key.update(Some(&settings.llm().api_key));
        self.lower_settings(&settings)
    }

    /// Lower `settings` into a build context, with the keyless embedding
    /// switch applied: the configuration's own lowering ([`Self::lower`]) and
    /// a per-call one ([`Self::build_engines_with_overrides`]) share it.
    fn lower_settings(&self, settings: &Settings) -> cognee_components::BackendBuildContext {
        let mut ctx = settings.backend_context();
        if self.keyless(settings, &ctx) && !settings.embedding_settings_configured() {
            apply_local_embedding(&mut ctx);
        }
        ctx
    }

    // Each `init_*` below carries an INFO span so that engine construction —
    // the bulk of a cold `warm()` — is visible in a trace.
    //
    // The spans go on these private constructors rather than on the public
    // accessors because the accessors run `versioned_accessor!`, whose read-lock
    // fast path returns a cached `Arc`. Instrumenting there would emit a span per
    // cache *hit* — thousands per pipeline run, all ~0s — drowning the handful
    // that represent real work. `init_*` runs only on the slow path: once per
    // component per config version, which is exactly the event worth timing.

    #[instrument(name = "cognee.component.storage", level = "info", skip_all, err)]
    async fn init_storage(&self) -> Result<Arc<dyn StorageTrait>, ComponentError> {
        let ctx = self.build_context().await?;
        self.registry.build_storage(&ctx).await
    }

    #[instrument(name = "cognee.component.database", level = "info", skip_all, err)]
    async fn init_database(&self) -> Result<Arc<dyn RelationalDb>, ComponentError> {
        let ctx = self.build_context().await?;
        self.registry.build_database(&ctx).await
    }

    /// Per-dataset storage when `enable_access_control`
    /// (`ENABLE_BACKEND_ACCESS_CONTROL`) is on, else `None`: every dataset's
    /// own graph and vector database, provisioned on first use
    /// (`docs/design/per-dataset-storage.md`). The graph and vector engines
    /// this manager hands out then route each call to the dataset of the
    /// current [`cognee_models::dataset_scope`]; this handle is for what spans
    /// datasets — deleting one's storage, prune.
    ///
    /// Cached per config version, like the components.
    ///
    /// # Errors
    /// [`ComponentError::Config`] when the configured graph or vector
    /// provider has no dataset database handler (Python's
    /// `multi_user_support_possible`).
    pub async fn dataset_storage(&self) -> Result<Option<Arc<DatasetStorage>>, ComponentError> {
        let current_ver = self.config.version();
        {
            let guard = self.dataset_storage.read().await;
            if let Some((ver, storage)) = &*guard
                && *ver == current_ver
            {
                return Ok(storage.clone());
            }
        }
        // The relational database first, without holding this slot's lock:
        // its own accessor takes the database slot.
        let enabled = self.settings().enable_access_control;
        let database = if enabled {
            Some(self.database().await?)
        } else {
            None
        };
        let mut guard = self.dataset_storage.write().await;
        if let Some((ver, storage)) = &*guard
            && *ver == current_ver
        {
            return Ok(storage.clone());
        }
        let storage = match database {
            Some(database) => {
                let ctx = self.build_context().await?;
                // Kept across configuration versions while it still serves the
                // configuration: a second storage would open every dataset's
                // stores again beside the first (an embedded graph allows one
                // writer), and a delete through one would not evict the other.
                match guard.as_ref().and_then(|(_, storage)| storage.clone()) {
                    Some(storage) if storage.serves(&ctx) => Some(storage),
                    _ => Some(self.registry.build_dataset_storage(&ctx, database)?),
                }
            }
            None => None,
        };
        *guard = Some((current_ver, storage.clone()));
        Ok(storage)
    }

    #[instrument(
        name = "cognee.component.embedding_engine",
        level = "info",
        skip_all,
        err
    )]
    async fn init_embedding_engine(&self) -> Result<Arc<dyn EmbeddingEngine>, ComponentError> {
        let ctx = self.build_context().await?;
        self.registry.build_embedding(&ctx).await
    }

    #[instrument(name = "cognee.component.llm", level = "info", skip_all, err)]
    async fn init_llm(&self) -> Result<Arc<dyn Llm>, ComponentError> {
        let ctx = self.build_context().await?;
        self.registry.build_llm(&ctx).await
    }

    /// Whether the configured LLM can make calls: its provider needs no API
    /// key, or one is set. Without one, [`PipelineContext::llm`] returns an
    /// LLM whose every call fails with "LLM API key is not set.".
    pub async fn llm_available(&self) -> Result<bool, ComponentError> {
        let ctx = self.build_context().await?;
        self.registry.llm_available(&ctx)
    }

    /// Build the session store selected by `session.store` (default
    /// `relational`: the session tables in this manager's relational
    /// database). Not cached: each pipeline/service build owns its store.
    #[instrument(name = "cognee.component.session_store", level = "info", skip_all, err)]
    pub async fn session_store(
        &self,
    ) -> Result<Arc<dyn cognee_session::SessionStore>, ComponentError> {
        let database = self.database().await?;
        let ctx = self.build_context().await?;
        self.registry.build_session_store(&ctx, database).await
    }

    /// Build the ontology resolver selected by `ontology.resolver`, loading
    /// `file_path` when given (a per-call override such as the CLI's
    /// `--ontology-file`) or else `ontology.file_path`. No path means the
    /// no-op resolver. Not cached: loading is per pipeline build.
    #[instrument(name = "cognee.component.ontology", level = "info", skip_all, err)]
    pub async fn ontology_resolver(
        &self,
        file_path: Option<&str>,
    ) -> Result<Arc<dyn cognee_ontology::OntologyResolver>, ComponentError> {
        let ctx = self.build_context().await?;
        self.registry.build_ontology_resolver(&ctx, file_path).await
    }

    /// Python's `keyless_local_defaults_apply` over a lowered context: no usable
    /// LLM ([`ComponentRegistry::llm_available`]) and the keyless defaults not
    /// switched off ([`Settings::keyless_defaults_disabled`]).
    ///
    /// A provider nothing is registered under counts as usable when a key is
    /// set (Python: a provider it does not know needs one); building it then
    /// fails, naming what is registered.
    fn keyless(&self, settings: &Settings, ctx: &cognee_components::BackendBuildContext) -> bool {
        let available = self
            .registry
            .llm_available(ctx)
            .unwrap_or_else(|_| !ctx.llm.api_key.trim().is_empty());
        !settings.keyless_defaults_disabled() && !available
    }

    /// The lowered context for the current config version without awaiting:
    /// the cached one when it is current, else a fresh lowering, cached when
    /// the slot is free (so the async accessors do not lower it again).
    fn current_context(&self) -> cognee_components::BackendBuildContext {
        let current_ver = self.config.version();
        if let Ok(guard) = self.context.try_read()
            && let Some((ver, ctx)) = &*guard
            && *ver == current_ver
        {
            return ctx.clone();
        }
        let ctx = self.lower();
        if let Ok(mut guard) = self.context.try_write() {
            *guard = Some((current_ver, ctx.clone()));
        }
        ctx
    }

    /// The embedding inputs cognify runs with: the configured embedder, or
    /// the local model when the keyless defaults switched to it. Prefer this
    /// over `settings().embedding()` wherever the embedder in use matters
    /// (e.g. labelling exported vectors).
    pub fn effective_embedding(&self) -> cognee_components::EmbeddingInputs {
        self.current_context().embedding
    }

    /// Whether cognify runs on local models because no LLM is usable: the
    /// `auto` graph extractor then resolves to GLiNER, and an unconfigured
    /// embedder to the local ONNX model (Python's
    /// `keyless_local_defaults_apply`).
    pub fn keyless_local_defaults_apply(&self) -> bool {
        let ctx = self.current_context();
        let settings = self.settings();
        self.keyless(&settings, &ctx)
    }

    /// The graph extractor a cognify run uses (Python's `resolve_extractor`):
    /// `selected` (the caller's per-call choice) unless blank, else
    /// `graph_extraction.backend`, resolved by
    /// [`cognee_components::resolve_graph_extractor_kind`] with `auto` decided
    /// by [`Self::keyless_local_defaults_apply`].
    ///
    /// `also_registered` reports kinds served outside this manager's registry
    /// (the bindings' process-wide shim), so a backend registered under
    /// `gliner_demo` there is not redirected to `gliner` either.
    pub fn resolve_graph_extractor(
        &self,
        selected: Option<&str>,
        also_registered: &dyn Fn(&str) -> bool,
    ) -> GraphExtractorChoice {
        let selected = match selected {
            Some(kind) if !kind.trim().is_empty() => kind.to_string(),
            _ => self.settings().graph_extraction().backend,
        };
        let keyless = self.keyless_local_defaults_apply();
        let is_registered =
            |kind: &str| self.registry.has_graph_extractor(kind) || also_registered(kind);
        let kind =
            cognee_components::resolve_graph_extractor_kind(&selected, keyless, &is_registered);
        let from_auto = cognee_components::is_auto_graph_extractor(&selected);
        if from_auto && kind == cognee_components::GLINER_GRAPH_EXTRACTOR {
            static NOTICE: std::sync::Once = std::sync::Once::new();
            NOTICE.call_once(|| {
                tracing::info!(
                    "no usable LLM is configured: the knowledge graph is extracted with the \
                     local GLiNER extractor"
                );
            });
        }
        GraphExtractorChoice { kind, from_auto }
    }

    /// Check the graph extractor a cognify run would use without building
    /// it: `selected` (the caller's choice) or, when blank,
    /// `graph_extraction.backend` must resolve to the LLM extractor, `auto`,
    /// or a registered kind. Callers that build the extractor only when a
    /// standard item needs it check the selection up front with this, so a
    /// typo fails even on a run that ends up extracting nothing. `auto` is
    /// not checked: whether it can be served depends on the LLM, which only a
    /// standard item needs.
    ///
    /// # Errors
    /// [`ComponentError::GraphExtractor`] naming the registered kinds, as
    /// [`Self::graph_extractor`] does.
    pub fn check_graph_extractor_selection(
        &self,
        selected: Option<&str>,
    ) -> Result<(), ComponentError> {
        let choice = self.resolve_graph_extractor(selected, &|_| false);
        if choice.is_llm() || choice.from_auto || self.registry.has_graph_extractor(&choice.kind) {
            return Ok(());
        }
        Err(ComponentError::GraphExtractor(format!(
            "no graph extractor is registered for kind {:?}; registered: {}",
            choice.kind,
            self.registry.graph_extractor_kinds().join(", ")
        )))
    }

    /// Build the graph-extraction backend for one cognify run.
    ///
    /// `kind` is the caller's selection, or `graph_extraction.backend` when
    /// `None`; it is resolved by [`Self::resolve_graph_extractor`]. `Ok(None)`
    /// means cognify's own LLM extractor (`llm`). The factory sees the
    /// resolved kind: as the spec when `spec` is a bare string, as its `kind`
    /// when it is an object.
    ///
    /// # Errors
    /// [`ComponentError::GraphExtractor`] when no backend is registered under
    /// the resolved kind (never a silent fallback to the LLM extractor), or
    /// whatever the factory returns.
    pub async fn graph_extractor(
        &self,
        kind: Option<&str>,
        spec: &serde_json::Value,
    ) -> Result<Option<Arc<dyn cognee_cognify::graph_backend::ChunkGraphExtractor>>, ComponentError>
    {
        let choice = self.resolve_graph_extractor(kind, &|_| false);
        if choice.is_llm() {
            return Ok(None);
        }
        let spec = choice.spec_for(spec);
        let ctx = self.build_context().await?;
        match self
            .registry
            .build_graph_extractor(&ctx, &choice.kind, &spec)
            .await
        {
            Some(built) => built.map(Some),
            None if choice.from_auto => Err(ComponentError::GraphExtractor(
                cognee_components::keyless_extractor_unavailable(
                    &self.registry.graph_extractor_kinds(),
                ),
            )),
            None => Err(ComponentError::GraphExtractor(format!(
                "no graph extractor is registered for kind {:?}; registered: {}",
                choice.kind,
                self.registry.graph_extractor_kinds().join(", ")
            ))),
        }
    }

    /// The configured `graph_extraction.backend`, resolved and built — what a
    /// cognify run uses when the caller made no per-call selection.
    ///
    /// The resolved kind is passed to the factory as its spec (a bare
    /// string), the same shape the bindings use for the configured default.
    /// `Ok(None)` is cognify's own LLM extractor; every entry point that builds
    /// a [`cognee_cognify::CognifyConfig`] from configuration attaches a
    /// `Some` with `with_graph_backend`, so the key is honoured everywhere.
    ///
    /// # Errors
    /// As [`Self::graph_extractor`]: an unregistered kind is an error, never a
    /// silent fallback to the LLM extractor.
    pub async fn configured_graph_extractor(
        &self,
    ) -> Result<Option<Arc<dyn cognee_cognify::graph_backend::ChunkGraphExtractor>>, ComponentError>
    {
        self.graph_extractor(None, &serde_json::Value::String(String::new()))
            .await
    }

    /// Return the [`Transcriber`] for the configured LLM provider, if supported.
    ///
    /// Returns `Ok(Some(_))` for OpenAI-compatible providers that expose audio
    /// transcription; `Ok(None)` for providers that do not (e.g. `litert`), so
    /// callers can skip registering the `AudioLoader` rather than failing.
    pub async fn transcriber(&self) -> Result<Option<Arc<dyn Transcriber>>, ComponentError> {
        let current_ver = self.config.version();
        // Fast path: read lock
        {
            let guard = self.transcriber.read().await;
            if let Some((ver, ref opt)) = *guard
                && ver == current_ver
            {
                return Ok(opt.clone());
            }
        }
        // Slow path: write lock with double-check
        let mut guard = self.transcriber.write().await;
        if let Some((ver, ref opt)) = *guard
            && ver == current_ver
        {
            return Ok(opt.clone());
        }
        let ctx = self.build_context().await?;
        let new = self.registry.build_transcriber(&ctx).await?;
        *guard = Some((current_ver, new.clone()));
        Ok(new)
    }

    /// The transcriber a cognify run reads audio documents with:
    /// [`Self::transcriber`], except that one that cannot be built (no API
    /// key, say) is replaced by one that fails with the build error, as
    /// [`Self::add_loader_registry`] does (`None` in a build without the audio
    /// loader). A run without audio, a keyless code
    /// project included, then never fails over it.
    pub async fn cognify_transcriber(&self) -> Option<Arc<dyn Transcriber>> {
        match self.transcriber().await {
            Ok(transcriber) => transcriber,
            #[cfg(feature = "audio-loader")]
            Err(error) => Some(Arc::new(UnavailableTranscriber(error.to_string()))),
            // No audio loader is compiled in, so nothing would use one.
            #[cfg(not(feature = "audio-loader"))]
            Err(error) => {
                tracing::debug!(%error, "no transcriber, and no audio loader to use one");
                None
            }
        }
    }

    /// The loaders `add` extracts text with: the default text, HTML, PDF, CSV
    /// and unstructured loaders, plus the image loader backed by
    /// [`Self::llm`] and the audio loader backed by [`Self::transcriber`].
    ///
    /// Python runs its image and audio loaders at `add` (`ingest_data.py`), so
    /// an image is stored as its description and an audio file as its
    /// transcript. Pass the result to
    /// [`AddPipeline::with_loader_registry`](cognee_ingestion::AddPipeline::with_loader_registry).
    ///
    /// Never fails: adding text needs no LLM, so an LLM that cannot be built
    /// only leaves the image loader out (logged), and an image input then fails
    /// as an unsupported document type. A keyless LLM is still registered; its
    /// calls fail with "LLM API key is not set.", as Python's image loader
    /// fails without a key. Audio follows the same rule: a provider without
    /// transcription leaves the audio loader out, and a transcriber that cannot
    /// be built (no API key, say) is replaced by one that fails with the build
    /// error, so a text `add` stays quiet while an audio input says what is
    /// missing.
    pub async fn add_loader_registry(&self) -> Arc<cognee_ingestion::LoaderRegistry> {
        // `ingestion.max_extracted_bytes` bounds what the CSV and unstructured
        // loaders may produce for one document.
        let max_extracted_bytes = self.config.read().max_extracted_bytes_usize();
        #[allow(unused_mut, reason = "mutated only with the media-loader features")]
        let mut registry =
            cognee_ingestion::LoaderRegistry::default_registry_with_max_extracted_bytes(
                max_extracted_bytes,
            );
        #[cfg(feature = "image-loader")]
        match self.llm().await {
            Ok(llm) => registry.register_image_loader(llm),
            Err(error) => {
                tracing::warn!(%error, "no LLM, so `add` cannot describe images");
            }
        }
        #[cfg(feature = "audio-loader")]
        match self.transcriber().await {
            Ok(Some(transcriber)) => registry.register_audio_loader(transcriber),
            Ok(None) => {
                tracing::debug!(
                    "the LLM provider has no transcriber, so `add` cannot transcribe audio"
                );
            }
            Err(error) => {
                registry.register_audio_loader(Arc::new(UnavailableTranscriber(error.to_string())))
            }
        }
        Arc::new(registry)
    }

    /// Release every cached component, so the OS resources they hold go away now
    /// instead of at an unspecified later time — or never.
    ///
    /// # Why every slot, not just the database
    ///
    /// The relational pool is the one that *cannot* be fixed by a drop: sqlx's
    /// destructor only flags the pool closed and lets its connections tear down
    /// concurrently, which for SQLite orphans the `-wal`/`-shm` sidecars (see
    /// [`cognee_database::close`], topoteretes/cognee-rs#132). It is closed
    /// explicitly, **first** — see the ordering note below.
    ///
    /// The other slots do release their resources on drop — but this cache **is
    /// the last strong reference**, so leaving them cached means they are never
    /// dropped and therefore never released. Measured on a warm manager: the
    /// embedded graph keeps an un-checkpointed `.wal` and a write lock on its
    /// database file; each `reqwest`-based engine keeps its idle keep-alive
    /// connections (one embedding pool, one LLM pool and a second, easily-missed
    /// LLM pool inside the transcriber); the ONNX embedding engine keeps an
    /// `ort::Session` whose destructor joins its worker threads. Emptying the
    /// slots is what runs those destructors.
    ///
    /// Slots that own something *closable* (graph, vector) get an awaited
    /// `close()` before the drop; the rest are just dropped. Both the graph
    /// `close()` and the plain drops run on [`tokio::task::spawn_blocking`],
    /// which is load-bearing rather than hygiene: the `ort::Session` destructor
    /// joins worker threads and the embedded graph's destructor runs a
    /// synchronous checkpoint, so dropping either inline would block a runtime
    /// worker for as long as that takes.
    ///
    /// The vector slot is dropped and closed like the rest, but note that the
    /// in-tree vector backends were **measured to own nothing closable**: the
    /// brute-force store is in-memory, and LanceDB holds no descriptor open
    /// between calls (its manifest writes are crash-safe renames). They inherit
    /// the no-op default [`cognee_vector::VectorDB::close`] deliberately — do not
    /// bolt a close tier onto LanceDB on the assumption that it must need one.
    /// Lance does install a process-lifetime CPU thread pool that no `close()`
    /// can reclaim; those threads are not a leak and not a regression.
    ///
    /// # Reuse and ordering
    ///
    /// Every component is **taken out of the cache** before it is closed, so this
    /// leaves the manager reusable — just cold: the next access rebuilds. Calling
    /// this twice is a no-op the second time, and calling it on a manager that
    /// never warmed does nothing at all. The slots are taken **one at a time**
    /// (acquire → `take()` → release), so no two write guards are ever held at
    /// once and none is held across an `.await`: the lock order against
    /// `services()` / `build_context` is unchanged and this cannot deadlock.
    ///
    /// **The relational close goes first, and that ordering is load-bearing.**
    /// Callers bound this teardown — the CLI wraps it in a `timeout` because a
    /// pool close waits for connections to come back and a command's runtime may
    /// have been dropped with one still checked out. Whatever runs first is the
    /// part that survives a budget that runs out, so the slot whose leak started
    /// all of this (the SQLite sidecars of #132) is closed before the graph
    /// checkpoint, the vector pool, and the ONNX thread join get their turn.
    /// Putting it last, as the first version of this did, let a timeout skip
    /// exactly the close the fix existed for.
    ///
    /// Nothing is mid-write against the relational pool by this point: the caller
    /// has already dropped the service bundle (see `HandleState::teardown`), and
    /// the HTTP server drains its pipeline registry before calling this. The
    /// stores are independent systems — the graph and vector backends do not write
    /// through this pool — so closing it first cannot cut a store's own teardown
    /// short.
    ///
    /// # Cost
    ///
    /// This is no longer a cheap relational reset. A caller that closes and then
    /// keeps using the manager pays a full re-warm: a fresh TLS handshake per HTTP
    /// engine, and for the ONNX provider a re-read of the model file.
    ///
    /// Failures are logged rather than returned: the caller is tearing the manager
    /// down and has no remedy, and the component is unusable either way.
    pub async fn close(&self) {
        self.teardown(CloseSharedStores::Yes).await;
    }

    /// Whether any component is currently cached — i.e. whether a teardown would
    /// have anything to release.
    ///
    /// Cheap and **non-blocking**, for a synchronous finalizer deciding whether to
    /// spin up a runtime at all. Every slot is probed, not just one: warming is
    /// slot-by-slot and can fail part-way (a bad LLM key fails after the SQLite
    /// pool and the embedded graph are already cached), and a probe that only
    /// looked at one slot would report "nothing to release" for a handle holding
    /// an open database.
    ///
    /// A contended lock counts as occupied: the safe direction is to attempt a
    /// teardown that turns out to be a no-op rather than to skip a real one.
    pub fn has_cached_components(&self) -> bool {
        fn occupied<T>(slot: &TokioRwLock<Option<T>>) -> bool {
            match slot.try_read() {
                Ok(guard) => guard.is_some(),
                Err(_) => true,
            }
        }

        occupied(&self.database)
            || occupied(&self.graph_db)
            || occupied(&self.vector_db)
            || self
                .retired
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .iter()
                .any(|retired| retired.engine.is_alive())
            || occupied(&self.embedding_engine)
            || occupied(&self.llm)
            || occupied(&self.transcriber)
            || occupied(&self.storage)
    }

    /// Evict every cached component **without** closing anything that is still
    /// shared, for the implicit teardown paths (a GC finalizer reclaiming a handle
    /// the program dropped on the floor).
    ///
    /// The difference from [`close`](Self::close) is only about *shared* state. A
    /// store's `close()` mutates the object behind the `Arc` — `LadybugAdapter`
    /// empties its inner slot, a Postgres adapter closes its pool, sqlx flags
    /// `PoolInner` closed — so it is visible to **every** surviving clone, and an
    /// in-flight operation holding one would fail its next query. `close()` is
    /// entitled to do that because the user asked; a finalizer is not.
    ///
    /// So this closes a component only when the cache holds its **last** strong
    /// reference, which is precisely the case where nobody can observe the
    /// difference. In the ordinary finalizer case — no operation in flight — that
    /// is every slot, so the resources (including the SQLite sidecars) are
    /// released exactly as `close()` would release them. When an operation *is* in
    /// flight, its components are left open and released when it finishes and its
    /// clone drops.
    ///
    /// The one thing not covered by that rule is the drop itself: a slot whose
    /// last reference this evicts is dropped on the blocking pool as usual.
    ///
    /// An embedded store left open this way is also not marked *releasing*
    /// (`cognee_utils::StoreClaim::mark_releasing`, which only an engine's
    /// `close()` does): until the in-flight operation drops it, its claim is
    /// live, so a new handle opening the same store is refused
    /// `STORE_IN_USE` at once instead of waiting for it, and this manager
    /// can still take the engine back on its next access. Use `close()` to
    /// hand a store over to another handle without the caller retrying.
    pub async fn release(&self) {
        self.teardown(CloseSharedStores::No).await;
    }

    /// Shared body of [`close`](Self::close) / [`release`](Self::release).
    async fn teardown(&self, shared: CloseSharedStores) {
        // Take each slot out sequentially. Never two guards at once, never a
        // guard across an `.await`.
        //
        // The **database slot goes first**, and the order is load-bearing rather
        // than cosmetic. Every `write().await` here can block on a concurrent
        // accessor, so acquiring the other six before it meant a caller that
        // bounds this teardown with a timeout (the CLI does) could spend its whole
        // budget waiting for, say, the graph lock and never reach the relational
        // close at all — leaving exactly the SQLite `-wal`/`-shm` sidecars the
        // bound exists to remove (topoteretes/cognee-rs#132). Taking it first
        // means the one teardown with an on-disk consequence is never queued
        // behind another slot's contention.
        // Take the relational slot AND close it before touching any other lock.
        //
        // Taking it first is not enough, and getting that wrong is worse than the
        // original order: `versioned_accessor!` holds a slot's write lock across
        // the whole `init_*().await`, so a concurrent warm (a cold ONNX session
        // load, a Postgres connect burning its timeout) can block the *next*
        // acquisition for seconds. With the close deferred until after all seven
        // takes, a caller that bounds this teardown — `cognee_cli::teardown` wraps
        // it in a 5 s timeout — can have its budget expire while blocked on, say,
        // the embedding lock. The future is dropped, `cognee_database::close`
        // never runs, and the SQLite `-wal`/`-shm` sidecars survive: the #132 leak
        // this method exists to fix. And because the slot was already emptied, no
        // later `close()` can reach that pool either — it is orphaned for the life
        // of the process.
        //
        // So the relational close is fully sequenced here, before any other lock
        // is requested, and cancellation past this point can only cost the
        // components that have no on-disk consequence.
        if let Some((_, db)) = self.database.write().await.take() {
            if shared.may_close(&db)
                && let Err(e) = db.close().await
            {
                tracing::warn!(error = %e, "failed to close the relational connection pool");
            }
            // The connection has no blocking destructor of its own, so dropping
            // it inline is fine.
            drop(db);
        }

        let graph = self.graph_db.write().await.take();
        let vector = self.vector_db.write().await.take();
        let embedding = self.embedding_engine.write().await.take();
        let llm = self.llm.write().await.take();
        let transcriber = self.transcriber.write().await.take();
        let storage = self.storage.write().await.take();
        // Closed through the routing graph and vector engines below.
        let _ = self.dataset_storage.write().await.take();
        // The lowered build context holds no OS resource, but a stale one would
        // outlive the config version it was built for; clear it with the rest.
        let _ = self.context.write().await.take();

        if let Some(slot) = graph {
            self.retire(StoreEngine::Graph(slot.engine), slot.fingerprint, shared)
                .await;
        }
        if let Some(slot) = vector {
            self.retire(StoreEngine::Vector(slot.engine), slot.fingerprint, shared)
                .await;
        }
        // Stores replaced earlier while an operation held them.
        self.sweep_retired(shared).await;

        if let Some((_, embedding)) = embedding {
            Self::drop_off_runtime(embedding, "embedding engine").await;
        }
        if let Some((_, llm)) = llm {
            Self::drop_off_runtime(llm, "llm").await;
        }
        if let Some((_, Some(transcriber))) = transcriber {
            Self::drop_off_runtime(transcriber, "transcriber").await;
        }
        if let Some((_, storage)) = storage {
            Self::drop_off_runtime(storage, "storage").await;
        }
    }

    /// Let go of a store engine the manager no longer serves.
    ///
    /// Closed (checkpointed, its files released) when `shared` allows — always
    /// for the explicit teardown, otherwise only when this is the last
    /// reference, so an operation using it never has it closed underneath it.
    /// One still held is remembered weakly in `retired`, with its fingerprint:
    /// its holder's last drop releases it, an explicit [`close`](Self::close)
    /// in the meantime closes it, and the slot can take it back
    /// ([`store_accessor`]). Either way this reference is dropped off the
    /// runtime: if the holder let go meanwhile, it is the last one, and a store
    /// destructor (lbug's checkpoint) must not run on a runtime worker.
    async fn retire(&self, engine: StoreEngine, fingerprint: String, shared: CloseSharedStores) {
        let what = engine.what();
        if shared.may_close_with(engine.strong_count()) {
            if let Err(error) = engine.close().await {
                tracing::warn!(%error, component = what, "failed to close the store");
            }
        } else {
            self.retired
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(RetiredStore {
                    fingerprint,
                    engine: engine.downgrade(),
                });
        }
        Self::drop_off_runtime(Arc::new(engine), what).await;
    }

    /// Retire again every retired store still alive (closing those `shared`
    /// now allows) and forget the ones already gone.
    async fn sweep_retired(&self, shared: CloseSharedStores) {
        let retired =
            std::mem::take(&mut *self.retired.lock().unwrap_or_else(PoisonError::into_inner));
        for store in retired {
            if let Some(engine) = store.engine.upgrade() {
                self.retire(engine, store.fingerprint, shared).await;
            }
        }
    }

    /// Take out of `retired` the first live store `matches` accepts, with its
    /// fingerprint.
    fn take_retired(
        &self,
        matches: impl Fn(&StoreEngine, &str) -> bool,
    ) -> Option<(StoreEngine, String)> {
        let mut retired = self.retired.lock().unwrap_or_else(PoisonError::into_inner);
        retired.retain(|store| store.engine.is_alive());
        let index = retired.iter().position(|store| {
            store
                .engine
                .upgrade()
                .is_some_and(|engine| matches(&engine, &store.fingerprint))
        })?;
        let store = retired.remove(index);
        store
            .engine
            .upgrade()
            .map(|engine| (engine, store.fingerprint))
    }

    /// Build the graph engine `ctx` selects (or `storage`'s routing engine).
    #[instrument(name = "cognee.component.graph_db", level = "info", skip_all, err)]
    async fn build_graph_engine(
        &self,
        storage: Option<&Arc<DatasetStorage>>,
        ctx: &BackendBuildContext,
    ) -> Result<Arc<dyn GraphDBTrait>, ComponentError> {
        match storage {
            Some(storage) => Ok(storage.graph_db()),
            None => self.registry.build_graph(ctx).await,
        }
    }

    /// Build the vector engine `ctx` selects (or `storage`'s routing engine).
    #[instrument(name = "cognee.component.vector_db", level = "info", skip_all, err)]
    async fn build_vector_engine(
        &self,
        storage: Option<&Arc<DatasetStorage>>,
        ctx: &BackendBuildContext,
    ) -> Result<Arc<dyn VectorDB>, ComponentError> {
        match storage {
            Some(storage) => Ok(storage.vector_db()),
            None => self.registry.build_vector(ctx).await,
        }
    }

    /// Run a component's destructor on the blocking pool and wait for it.
    ///
    /// Not hygiene: the destructors behind these `Arc`s block. An `ort::Session`
    /// joins its inference worker threads and an embedded graph runs a
    /// synchronous WAL checkpoint, either of which would stall an async worker if
    /// dropped inline. Awaiting the join (instead of firing and forgetting) is
    /// what makes a subsequent re-warm on the same path safe — it must not race
    /// the destructor it is replacing.
    ///
    /// A `JoinError` is only reachable if the destructor itself panicked; log it
    /// and continue, since the caller is tearing down and has no remedy.
    async fn drop_off_runtime<T: Send + Sync + ?Sized + 'static>(
        component: Arc<T>,
        what: &'static str,
    ) {
        if let Err(e) = tokio::task::spawn_blocking(move || drop(component)).await {
            tracing::warn!(error = %e, component = what, "component destructor panicked during close");
        }
    }
}

// Versioned accessor helper macro — avoids repeating the double-checked
// locking pattern for each component.
macro_rules! versioned_accessor {
    ($self:ident, $field:ident, $init_fn:ident) => {{
        let current_ver = $self.config.version();
        // Fast path: read lock to check cache hit
        {
            let guard = $self.$field.read().await;
            if let Some((ver, ref component)) = *guard {
                if ver == current_ver {
                    return Ok(Arc::clone(component));
                }
            }
        }
        // Slow path: write lock to reinitialize
        let mut guard = $self.$field.write().await;
        // Double-check (another task may have reinitialized while we waited)
        if let Some((ver, ref component)) = *guard {
            if ver == current_ver {
                return Ok(Arc::clone(component));
            }
        }
        let new = $self.$init_fn().await?;
        *guard = Some((current_ver, Arc::clone(&new)));
        Ok(new)
    }};
}

/// The accessor of an embedded-store slot (graph, vector); see [`StoreSlot`].
///
/// 1. Same version: the cached engine.
/// 2. New version, same store inputs (the fingerprint, or the same per-dataset
///    storage): the cached engine, re-stamped. An unrelated setter call never
///    touches a store an operation is using.
/// 3. A live engine this manager retired while an operation held it (a
///    `release()` mid-operation) and that was built from these inputs: taken
///    back, instead of opening its store a second time.
/// 4. Otherwise the replacement is built while the old engine stays in the
///    slot; on success the old one is retired after the lock is released. Any
///    failure leaves the slot as it was.
/// 5. The replacement is refused because the store is already open
///    (`StoreInUse`): if the refused path is held by an engine of this manager
///    (the slot's, or a retired one), the new inputs name that same store with
///    another option — that engine keeps being served, and the change is
///    recorded as pending and applies when the store is next opened. A path
///    held by anyone else is that holder's: STORE_IN_USE is returned and the
///    slot is untouched. Nothing is ever closed or reopened here, and a
///    pending change is not retried on every access.
macro_rules! store_accessor {
    ($self:ident, $field:ident, $variant:ident, $build:ident, $fingerprint:ident) => {{
        let current_ver = $self.config.version();
        {
            let guard = $self.$field.read().await;
            if let Some(slot) = &*guard
                && slot.ver == current_ver
            {
                return Ok(Arc::clone(&slot.engine));
            }
        }
        // Inputs first, without this slot's lock: they take other slots' locks.
        let storage = $self.dataset_storage().await?;
        let ctx = $self.build_context().await?;
        let fingerprint = match &storage {
            Some(storage) => format!("dataset-storage:{:p}", Arc::as_ptr(storage)),
            None => $self.registry.$fingerprint(&ctx),
        };
        let mut guard = $self.$field.write().await;
        if let Some(slot) = guard.as_mut() {
            if slot.ver == current_ver {
                return Ok(Arc::clone(&slot.engine));
            }
            if slot.fingerprint == fingerprint {
                slot.ver = current_ver;
                slot.pending = None;
                return Ok(Arc::clone(&slot.engine));
            }
            if slot.pending.as_deref() == Some(fingerprint.as_str()) {
                slot.ver = current_ver;
                return Ok(Arc::clone(&slot.engine));
            }
        }
        let retired = $self.take_retired(|engine, retired_fingerprint| {
            matches!(engine, StoreEngine::$variant(_)) && retired_fingerprint == fingerprint
        });
        if let Some((StoreEngine::$variant(engine), _)) = retired {
            let old = guard.replace(StoreSlot {
                ver: current_ver,
                fingerprint,
                pending: None,
                engine: Arc::clone(&engine),
            });
            drop(guard);
            if let Some(old) = old {
                $self
                    .retire(StoreEngine::$variant(old.engine), old.fingerprint, CloseSharedStores::No)
                    .await;
            }
            return Ok(engine);
        }
        // Unlogged: a refusal by the store this slot itself holds is parked
        // as pending below, not a misconfiguration to warn about. A refusal
        // passed on to the caller is logged here instead, once.
        match cognee_utils::store_claim::unlogged($self.$build(storage.as_ref(), &ctx)).await {
            Ok(new) => {
                let old = guard.replace(StoreSlot {
                    ver: current_ver,
                    fingerprint,
                    pending: None,
                    engine: Arc::clone(&new),
                });
                drop(guard);
                if let Some(old) = old {
                    $self
                        .retire(StoreEngine::$variant(old.engine), old.fingerprint, CloseSharedStores::No)
                        .await;
                }
                Ok(new)
            }
            Err(ComponentError::StoreInUse(in_use)) => {
                if let Some(slot) = guard.as_mut()
                    && slot.engine.store_paths().iter().any(|p| p == in_use.path())
                {
                    tracing::warn!(
                        component = StoreEngine::$variant(Arc::clone(&slot.engine)).what(),
                        path = %in_use.path().display(),
                        "the store's configuration changed, but the change names the store \
                         already open; it applies when the store is next opened"
                    );
                    slot.ver = current_ver;
                    slot.pending = Some(fingerprint);
                    return Ok(Arc::clone(&slot.engine));
                }
                let retired = $self.take_retired(|engine, _| {
                    matches!(engine, StoreEngine::$variant(_))
                        && engine.store_paths().iter().any(|p| p == in_use.path())
                });
                if let Some((StoreEngine::$variant(engine), retired_fingerprint)) = retired {
                    tracing::warn!(
                        component = StoreEngine::$variant(Arc::clone(&engine)).what(),
                        path = %in_use.path().display(),
                        "the store's configuration changed while an operation held it; \
                         serving it until it is next opened"
                    );
                    let old = guard.replace(StoreSlot {
                        ver: current_ver,
                        fingerprint: retired_fingerprint,
                        pending: Some(fingerprint),
                        engine: Arc::clone(&engine),
                    });
                    drop(guard);
                    if let Some(old) = old {
                        $self
                            .retire(StoreEngine::$variant(old.engine), old.fingerprint, CloseSharedStores::No)
                            .await;
                    }
                    return Ok(engine);
                }
                in_use.log_refusal();
                Err(ComponentError::StoreInUse(in_use))
            }
            Err(error) => {
                // A factory that flattened a refusal into another error's
                // message: still logged, as the unlogged open did not.
                if cognee_utils::mentions_store_in_use(&error.to_string()) {
                    tracing::warn!("refused a second open of an embedded store: {error}");
                }
                Err(error)
            }
        }
    }};
}

#[async_trait]
impl PipelineContext for ComponentManager {
    async fn storage(&self) -> Result<Arc<dyn StorageTrait>, ComponentError> {
        versioned_accessor!(self, storage, init_storage)
    }

    async fn database(&self) -> Result<Arc<dyn RelationalDb>, ComponentError> {
        versioned_accessor!(self, database, init_database)
    }

    /// The shared graph store, or — with `enable_access_control` — the engine
    /// that routes every call to the current dataset's own graph.
    async fn graph_db(&self) -> Result<Arc<dyn GraphDBTrait>, ComponentError> {
        store_accessor!(
            self,
            graph_db,
            Graph,
            build_graph_engine,
            graph_store_fingerprint
        )
    }

    /// The shared vector store, or the per-dataset routing engine; see
    /// [`PipelineContext::graph_db`].
    async fn vector_db(&self) -> Result<Arc<dyn VectorDB>, ComponentError> {
        store_accessor!(
            self,
            vector_db,
            Vector,
            build_vector_engine,
            vector_store_fingerprint
        )
    }

    async fn embedding_engine(&self) -> Result<Arc<dyn EmbeddingEngine>, ComponentError> {
        versioned_accessor!(self, embedding_engine, init_embedding_engine)
    }

    async fn llm(&self) -> Result<Arc<dyn Llm>, ComponentError> {
        versioned_accessor!(self, llm, init_llm)
    }
}

/// A resolved graph-extractor selection: see
/// [`ComponentManager::resolve_graph_extractor`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GraphExtractorChoice {
    /// The kind to build; [`cognee_components::LLM_GRAPH_EXTRACTOR`] is
    /// cognify's own LLM extractor.
    pub kind: String,
    /// Reached through `auto`: a missing backend is then a keyless-setup
    /// problem (no usable LLM), not an unknown kind the caller named.
    pub from_auto: bool,
}

impl GraphExtractorChoice {
    /// Whether this is cognify's own LLM extractor, the only one that needs
    /// the LLM to build a graph.
    #[must_use]
    pub fn is_llm(&self) -> bool {
        self.kind == cognee_components::LLM_GRAPH_EXTRACTOR
    }

    /// `spec` as the factory receives it: a bare string becomes the resolved
    /// kind, an object gets the resolved kind as its `kind`, so the factory
    /// never sees `auto` or an alias however the caller spelled it.
    #[must_use]
    pub fn spec_for(&self, spec: &serde_json::Value) -> serde_json::Value {
        match spec {
            serde_json::Value::Object(map) => {
                let mut map = map.clone();
                map.insert(
                    "kind".to_string(),
                    serde_json::Value::String(self.kind.clone()),
                );
                serde_json::Value::Object(map)
            }
            _ => serde_json::Value::String(self.kind.clone()),
        }
    }
}

/// Switch `ctx`'s embedder to the local ONNX model: the embedding half of
/// cognify's keyless defaults (Python's `resolve_embedding_defaults`), applied
/// only when no embedding setting was configured.
fn apply_local_embedding(ctx: &mut cognee_components::BackendBuildContext) {
    let (provider, model, dimensions) = cognee_components::LOCAL_EMBEDDING;
    tracing::info!(
        provider,
        model,
        "no usable LLM and no embedding settings are configured: embeddings run on the \
         local model"
    );
    ctx.embedding.provider = provider.to_string();
    ctx.embedding.model = model.to_string();
    ctx.embedding.dimensions = dimensions as usize;
    ctx.embedding.endpoint = None;
    ctx.embedding.api_key = None;
    ctx.embedding_dimensions = dimensions as usize;
}

/// Stands in for a transcriber that could not be built, so that only an audio
/// input fails, with the reason.
#[cfg(feature = "audio-loader")]
struct UnavailableTranscriber(String);

#[cfg(feature = "audio-loader")]
#[async_trait]
impl Transcriber for UnavailableTranscriber {
    async fn transcribe_audio(
        &self,
        _audio: &[u8],
        _format: &str,
        _language_hint: Option<&str>,
        _prompt_hint: Option<&str>,
    ) -> cognee_llm::LlmResult<cognee_llm::TranscriptionOutput> {
        Err(cognee_llm::LlmError::ConfigError(format!(
            "audio needs a transcriber, which could not be built: {}",
            self.0
        )))
    }

    fn transcription_model(&self) -> &str {
        ""
    }
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code — panics are acceptable failures"
)]
mod tests {
    use super::*;
    use crate::config::{ConfigManager, Settings};

    /// A registry that also serves a stub `gliner` graph extractor.
    fn registry_with_gliner() -> ComponentRegistry {
        struct GlinerStub;
        #[async_trait]
        impl cognee_components::GraphExtractorFactory for GlinerStub {
            fn provider(&self) -> &str {
                cognee_components::GLINER_GRAPH_EXTRACTOR
            }
            async fn build(
                &self,
                _ctx: &cognee_components::BackendBuildContext,
                spec: &serde_json::Value,
            ) -> Result<Arc<dyn cognee_cognify::graph_backend::ChunkGraphExtractor>, ComponentError>
            {
                // The factory sees the resolved kind, never `auto` or the alias.
                assert_eq!(spec, &serde_json::json!("gliner"));
                Ok(Arc::new(
                    cognee_cognify::graph_backend::MockChunkGraphExtractor::new(),
                ))
            }
        }
        let mut registry = ComponentRegistry::with_builtins();
        registry
            .register_graph_extractor(Arc::new(GlinerStub))
            .unwrap();
        registry
    }

    /// A manager over stock settings: no LLM key, no embedding setting.
    fn keyless_cm(registry: ComponentRegistry) -> ComponentManager {
        ComponentManager::with_registry(ConfigManager::new(Settings::default()), registry)
    }

    /// Python's `resolve_extractor` cases: `auto` (the default) follows
    /// whether an LLM is usable, an explicit selection beats
    /// `GRAPH_EXTRACTOR`, `gliner_demo` is `gliner`, and any other kind is
    /// passed through for the registry to judge.
    #[test]
    fn the_extractor_resolves_like_python() {
        let cm = keyless_cm(ComponentRegistry::with_builtins());
        assert_eq!(cm.settings().graph_extraction().backend, "auto");
        assert!(cm.keyless_local_defaults_apply());
        assert_eq!(cm.resolve_graph_extractor(None, &|_| false).kind, "gliner");
        assert_eq!(
            cm.resolve_graph_extractor(Some(" AUTO "), &|_| false).kind,
            "gliner"
        );
        assert_eq!(
            cm.resolve_graph_extractor(Some(""), &|_| false).kind,
            "gliner"
        );
        assert_eq!(
            cm.resolve_graph_extractor(Some("LLM"), &|_| false).kind,
            "llm"
        );
        assert_eq!(
            cm.resolve_graph_extractor(Some("gliner_demo"), &|_| false)
                .kind,
            "gliner"
        );
        assert_eq!(
            cm.resolve_graph_extractor(Some("custom-kind"), &|_| false)
                .kind,
            "custom-kind"
        );

        cm.config().set_llm_api_key("sk-test");
        assert!(!cm.keyless_local_defaults_apply());
        assert_eq!(cm.resolve_graph_extractor(None, &|_| false).kind, "llm");
        assert_eq!(
            cm.resolve_graph_extractor(Some("gliner"), &|_| false).kind,
            "gliner"
        );

        cm.config()
            .set("graph_extractor", serde_json::json!("gliner_demo"))
            .unwrap();
        assert_eq!(cm.resolve_graph_extractor(None, &|_| false).kind, "gliner");
        assert_eq!(
            cm.resolve_graph_extractor(Some("llm"), &|_| false).kind,
            "llm",
            "the per-call selection beats GRAPH_EXTRACTOR"
        );
    }

    /// The registry stays the authority: a backend registered under
    /// `gliner_demo` (here, or in the caller's own registry) is not redirected
    /// to `gliner`; `auto` cannot be registered; the choice records whether
    /// it came from `auto`, and the factory's spec carries the resolved kind.
    #[test]
    fn a_registered_kind_is_never_rewritten() {
        let cm = keyless_cm(ComponentRegistry::with_builtins());
        let served = |kind: &str| kind == "gliner_demo";
        assert_eq!(
            cm.resolve_graph_extractor(Some("gliner_demo"), &served)
                .kind,
            "gliner_demo"
        );

        let choice = cm.resolve_graph_extractor(None, &|_| false);
        assert!(choice.from_auto && !choice.is_llm());
        let choice = cm.resolve_graph_extractor(Some("gliner_demo"), &|_| false);
        assert!(!choice.from_auto);
        assert_eq!(
            choice.spec_for(&serde_json::json!({ "kind": "gliner_demo", "threshold": 0.4 })),
            serde_json::json!({ "kind": "gliner", "threshold": 0.4 })
        );
        assert_eq!(
            choice.spec_for(&serde_json::json!("x")),
            serde_json::json!("gliner")
        );

        struct AutoNamed;
        #[async_trait]
        impl cognee_components::GraphExtractorFactory for AutoNamed {
            fn provider(&self) -> &str {
                "Auto"
            }
            async fn build(
                &self,
                _ctx: &cognee_components::BackendBuildContext,
                _spec: &serde_json::Value,
            ) -> Result<Arc<dyn cognee_cognify::graph_backend::ChunkGraphExtractor>, ComponentError>
            {
                unreachable!("never registered")
            }
        }
        let mut registry = ComponentRegistry::with_builtins();
        assert!(
            registry
                .register_graph_extractor(Arc::new(AutoNamed))
                .is_err()
        );
    }

    /// An LLM that needs no key keeps `auto` on the LLM: the mock LLM, and
    /// Bedrock (AWS credentials).
    #[test]
    fn a_keyless_llm_provider_counts_as_usable() {
        let cm = keyless_cm(ComponentRegistry::with_builtins());
        cm.config()
            .set("llm_mock", serde_json::json!(true))
            .unwrap();
        assert_eq!(cm.resolve_graph_extractor(None, &|_| false).kind, "llm");

        let cm = keyless_cm(ComponentRegistry::with_builtins());
        cm.config()
            .set("llm_provider", serde_json::json!("bedrock"))
            .unwrap();
        assert_eq!(cm.resolve_graph_extractor(None, &|_| false).kind, "llm");

        // A key-requiring provider without its key is not usable.
        let cm = keyless_cm(ComponentRegistry::with_builtins());
        cm.config()
            .set("llm_provider", serde_json::json!("anthropic"))
            .unwrap();
        assert_eq!(cm.resolve_graph_extractor(None, &|_| false).kind, "gliner");
    }

    /// The preflight-skip switches and a mock embedder keep the given config:
    /// no rerouting to local models (Python's `_skip_preflight`).
    #[test]
    fn the_skip_switches_keep_the_llm_extractor() {
        for (key, value) in [
            ("skip_preflight", serde_json::json!(true)),
            ("skip_connection_test", serde_json::json!(true)),
            ("mock_embedding", serde_json::json!("true")),
        ] {
            let cm = keyless_cm(ComponentRegistry::with_builtins());
            cm.config().set(key, value).unwrap();
            assert!(!cm.keyless_local_defaults_apply(), "{key}");
            assert_eq!(
                cm.resolve_graph_extractor(None, &|_| false).kind,
                "llm",
                "{key}"
            );
        }
    }

    /// With no usable LLM, `auto` builds the registered GLiNER extractor; an
    /// explicit `llm` still means the built-in one.
    #[tokio::test]
    async fn auto_builds_gliner_without_an_llm() {
        let cm = keyless_cm(registry_with_gliner());
        assert!(cm.configured_graph_extractor().await.unwrap().is_some());
        assert!(
            cm.graph_extractor(Some("gliner_demo"), &serde_json::json!("gliner_demo"))
                .await
                .unwrap()
                .is_some()
        );
        assert!(
            cm.graph_extractor(Some("llm"), &serde_json::json!("llm"))
                .await
                .unwrap()
                .is_none()
        );
    }

    /// `auto` never falls back to the LLM extractor: with no LLM and no GLiNER
    /// registered it fails, saying how to fix the setup. A GLiNER selection
    /// made by name gets the plain unknown-kind error.
    #[tokio::test]
    async fn auto_without_gliner_is_a_keyless_setup_error() {
        let cm = keyless_cm(ComponentRegistry::with_builtins());
        let Err(error) = cm.configured_graph_extractor().await else {
            panic!("auto must not fall back to the LLM extractor");
        };
        let message = error.to_string();
        assert!(message.contains("no usable LLM is configured"), "{message}");
        assert!(message.contains("LLM_API_KEY"), "{message}");

        let Err(error) = cm
            .graph_extractor(Some("gliner"), &serde_json::json!("gliner"))
            .await
        else {
            panic!("nothing serves gliner");
        };
        assert!(
            error
                .to_string()
                .contains("no graph extractor is registered"),
            "{error}"
        );
    }

    /// The embedding half: with no usable LLM and no embedding setting, the
    /// embedder is the local ONNX model; any embedding setting, a usable LLM
    /// or a skip switch keeps the configured one.
    #[tokio::test]
    async fn keyless_embeddings_use_the_local_model_only_when_unconfigured() {
        let (local_provider, local_model, local_dims) = cognee_components::LOCAL_EMBEDDING;

        let cm = keyless_cm(ComponentRegistry::with_builtins());
        let ctx = cm.build_context().await.unwrap();
        assert_eq!(ctx.embedding.provider, local_provider);
        assert_eq!(ctx.embedding.model, local_model);
        assert_eq!(ctx.embedding.dimensions, local_dims as usize);
        assert_eq!(ctx.embedding_dimensions, local_dims as usize);
        assert!(ctx.embedding.api_key.is_none());

        let stock = cognee_components::EmbeddingConfig::default();
        let configured: [(&str, serde_json::Value); 5] = [
            ("llm_api_key", serde_json::json!("sk-test")),
            (
                "embedding_model",
                serde_json::json!("text-embedding-3-large"),
            ),
            (
                "embedding_endpoint",
                serde_json::json!("http://localhost:11434"),
            ),
            ("embedding_api_key", serde_json::json!("sk-embed")),
            ("skip_preflight", serde_json::json!(true)),
        ];
        for (key, value) in configured {
            let cm = keyless_cm(ComponentRegistry::with_builtins());
            cm.config().set(key, value).unwrap();
            let ctx = cm.build_context().await.unwrap();
            assert_eq!(ctx.embedding.provider, stock.provider, "{key}");
        }
    }

    /// The analytics key is the manager's resolved `llm.api_key` (here from
    /// `LLM_API_KEY`, the variable Python hashes, so one key gives one
    /// `api_key_tracking_id` in both SDKs), it follows a key set from code once
    /// the config is rebuilt, and it is unregistered with the manager. Checked
    /// on the manager's own registration: other tests in this binary build
    /// managers concurrently, so the process-wide aggregate is covered in
    /// `cognee-telemetry` instead.
    #[test]
    fn telemetry_key_is_the_resolved_llm_key_of_this_manager() {
        let mut settings = Settings::default();
        settings.overlay_from(&cognee_config_core::MapEnv::new().with("LLM_API_KEY", "sk-x"));
        let cm = ComponentManager::new(ConfigManager::new(settings));
        assert_eq!(cm.telemetry_key.registered().as_deref(), Some("sk-x"));

        cm.config().set_llm_api_key("sk-from-code");
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        rt.block_on(cm.build_context()).unwrap();
        assert_eq!(
            cm.telemetry_key.registered().as_deref(),
            Some("sk-from-code")
        );
    }

    /// `ENABLE_BACKEND_ACCESS_CONTROL=true` builds per-dataset storage, and
    /// the graph and vector engines route through it: a call outside every
    /// dataset scope fails, one inside reaches that dataset's own store.
    #[cfg(feature = "testing")]
    #[test]
    fn access_control_builds_per_dataset_storage() {
        let root = tempfile::tempdir().unwrap();
        let mut settings = Settings::default();
        settings.overlay_from(
            &cognee_config_core::MapEnv::new()
                .with("ENABLE_BACKEND_ACCESS_CONTROL", "true")
                .with("GRAPH_DATABASE_PROVIDER", "mock")
                .with("VECTOR_DB_PROVIDER", "mock"),
        );
        let cm = ComponentManager::new(ConfigManager::new(settings));
        cm.config()
            .set_system_root_directory(&root.path().to_string_lossy());
        cm.config()
            .set(
                "relational_db_url",
                serde_json::json!(format!(
                    "sqlite:{}?mode=rwc",
                    root.path().join("cognee.db").display()
                )),
            )
            .unwrap();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let storage = cm
                .dataset_storage()
                .await
                .unwrap()
                .expect("per-dataset storage");
            assert_eq!(storage.handler_names(), ("memory", "memory"));
            let graph = cm.graph_db().await.unwrap();
            assert!(
                graph.is_empty().await.is_err(),
                "unscoped access fails closed"
            );

            let owner = uuid::Uuid::new_v4();
            let dataset =
                cognee_models::Dataset::new("ds".into(), owner, None, uuid::Uuid::new_v4());
            let id = dataset.id;
            let db = cm.database().await.unwrap();
            cognee_database::IngestDb::create_dataset(&*db, dataset)
                .await
                .unwrap();
            let empty = cognee_models::dataset_scope::with_dataset(id, graph.is_empty())
                .await
                .unwrap();
            assert!(empty);
            cm.close().await;
        });
    }

    /// A configuration change that does not touch storage keeps the same
    /// per-dataset storage; one that does builds a new one.
    #[cfg(feature = "testing")]
    #[test]
    fn per_dataset_storage_survives_unrelated_config_changes() {
        let root = tempfile::tempdir().unwrap();
        let mut settings = Settings::default();
        settings.overlay_from(
            &cognee_config_core::MapEnv::new()
                .with("ENABLE_BACKEND_ACCESS_CONTROL", "true")
                .with("GRAPH_DATABASE_PROVIDER", "mock")
                .with("VECTOR_DB_PROVIDER", "mock")
                // Off the keyless defaults, under which an LLM key does
                // switch the embedder back from the local model.
                .with("COGNEE_SKIP_PREFLIGHT", "true"),
        );
        let cm = ComponentManager::new(ConfigManager::new(settings));
        cm.config()
            .set_system_root_directory(&root.path().to_string_lossy());
        cm.config()
            .set(
                "relational_db_url",
                serde_json::json!(format!(
                    "sqlite:{}?mode=rwc",
                    root.path().join("cognee.db").display()
                )),
            )
            .unwrap();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let first = cm.dataset_storage().await.unwrap().unwrap();
            cm.config().set_llm_api_key("sk-other");
            let same = cm.dataset_storage().await.unwrap().unwrap();
            assert!(
                Arc::ptr_eq(&first, &same),
                "an LLM key does not touch storage"
            );
            cm.config().set_embedding_dimensions(7);
            let rebuilt = cm.dataset_storage().await.unwrap().unwrap();
            assert!(!Arc::ptr_eq(&first, &rebuilt), "the embedding width does");
            cm.close().await;
        });
    }

    /// The flag off (the default) leaves the shared stores and no storage.
    #[test]
    fn no_access_control_means_shared_stores() {
        let cm = ComponentManager::new(ConfigManager::new(Settings::default()));
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        assert!(rt.block_on(cm.dataset_storage()).unwrap().is_none());
    }

    fn cm_with_provider(provider: &str) -> ComponentManager {
        let settings = Settings {
            sections: [
                (
                    "llm.provider".to_string(),
                    serde_json::json!(provider.to_string()),
                ),
                (
                    "llm.api_key".to_string(),
                    serde_json::json!("sk-test".to_string()),
                ),
                (
                    "llm.model".to_string(),
                    serde_json::json!("gpt-4o-mini".to_string()),
                ),
            ]
            .into(),
            ..Settings::default()
        };
        ComponentManager::new(ConfigManager::new(settings))
    }

    #[tokio::test]
    async fn transcriber_returns_some_for_openai() {
        let cm = cm_with_provider("openai");
        let result = cm
            .transcriber()
            .await
            .expect("transcriber() should not error");
        assert!(
            result.is_some(),
            "openai provider must yield Some(transcriber)"
        );
    }

    #[tokio::test]
    async fn transcriber_returns_none_for_unknown_provider() {
        // Any non-openai provider (e.g. "mock") returns None — audio gracefully unsupported.
        let settings = Settings {
            sections: [
                (
                    "llm.provider".to_string(),
                    serde_json::json!("mock".to_string()),
                ),
                ("llm.api_key".to_string(), serde_json::json!(String::new())),
            ]
            .into(),
            ..Settings::default()
        };
        let cm = ComponentManager::new(ConfigManager::new(settings));
        let result = cm
            .transcriber()
            .await
            .expect("transcriber() should not error for mock");
        assert!(result.is_none(), "non-openai provider must yield None");
    }

    /// Python runs its image and audio loaders at `add`, so with an OpenAI
    /// LLM the add registry has both (SDK-1039 P15).
    #[cfg(all(feature = "image-loader", feature = "audio-loader"))]
    #[tokio::test]
    async fn add_loader_registry_has_image_and_audio_for_openai() {
        let cm = cm_with_provider("openai");
        let registry = cm.add_loader_registry().await;
        assert!(registry.get("text").is_some());
        assert_eq!(
            registry.get("image").map(|l| l.engine_name()),
            Some("image_loader")
        );
        assert_eq!(
            registry.get("audio").map(|l| l.engine_name()),
            Some("audio_loader")
        );
    }

    /// A provider with no transcriber leaves the audio loader out without
    /// failing: adding text needs neither.
    #[tokio::test]
    async fn add_loader_registry_without_transcriber_has_no_audio() {
        let settings = Settings {
            sections: [
                (
                    "llm.provider".to_string(),
                    serde_json::json!("mock".to_string()),
                ),
                ("llm.api_key".to_string(), serde_json::json!(String::new())),
            ]
            .into(),
            ..Settings::default()
        };
        let cm = ComponentManager::new(ConfigManager::new(settings));
        let registry = cm.add_loader_registry().await;
        assert!(registry.get("text").is_some());
        assert!(registry.get("audio").is_none());
    }

    /// SDK-2007: the add registry's CSV loader enforces the configured
    /// `ingestion.max_extracted_bytes`, not the 256 MiB default, so a CSV
    /// that the default admits fails with `LimitExceeded` under a small cap.
    #[cfg(feature = "csv-loader")]
    #[tokio::test]
    async fn add_loader_registry_applies_the_configured_extraction_cap() {
        use cognee_ingestion::{LoaderError, LoaderOutput};

        let doc = cognee_models::Document {
            base: cognee_models::DataPoint::new("CsvDocument", None),
            document_type: "csv".to_string(),
            name: "wide.csv".to_string(),
            raw_data_location: "file:///tmp/wide.csv".to_string(),
            mime_type: "text/csv".to_string(),
            source_mime_type: None,
            extension: "csv".to_string(),
            data_id: uuid::Uuid::new_v4(),
            external_metadata: None,
        };
        // ~64 header bytes repeated on each of 200 rows: ~14 KiB of rows.
        let mut csv =
            String::from("column_one_with_a_long_name,column_two_with_a_long_name,col3\n");
        for i in 0..200 {
            csv.push_str(&format!("{i},{i},{i}\n"));
        }

        let cm = ComponentManager::new(ConfigManager::new(Settings::default()));
        let registry = cm.add_loader_registry().await;
        let csv_loader = registry.get("csv").expect("csv loader is registered");
        assert!(matches!(
            csv_loader.extract(csv.as_bytes(), &doc).await,
            Ok(LoaderOutput::Rows(_))
        ));

        let settings = Settings {
            max_extracted_bytes: 4096,
            ..Settings::default()
        };
        let cm = ComponentManager::new(ConfigManager::new(settings));
        let registry = cm.add_loader_registry().await;
        let csv_loader = registry.get("csv").expect("csv loader is registered");
        match csv_loader.extract(csv.as_bytes(), &doc).await {
            Err(LoaderError::LimitExceeded { limit, .. }) => assert_eq!(limit, 4096),
            Ok(_) => panic!("expected LimitExceeded at the configured cap, got rows"),
            Err(e) => panic!("expected LimitExceeded at the configured cap, got {e}"),
        }
    }

    /// A provider with transcription but no API key gets an audio loader whose
    /// transcriber fails with the build error, so an audio input names what is
    /// missing instead of reporting an unsupported document type.
    #[cfg(feature = "audio-loader")]
    #[tokio::test]
    async fn a_transcriber_that_cannot_be_built_fails_audio_with_the_reason() {
        let settings = Settings {
            sections: [(
                "llm.provider".to_string(),
                serde_json::json!("openai".to_string()),
            )]
            .into(),
            ..Settings::default()
        };
        let cm = ComponentManager::new(ConfigManager::new(settings));
        let reason = cm
            .transcriber()
            .await
            .err()
            .expect("no key, no transcriber");
        let registry = cm.add_loader_registry().await;
        assert!(
            registry.get("audio").is_some(),
            "audio is routed to a loader that explains the failure"
        );

        let error = UnavailableTranscriber(reason.to_string())
            .transcribe_audio(b"audio", "mp3", None, None)
            .await
            .expect_err("only an audio input fails");
        let message = error.to_string();
        assert!(message.contains("audio needs a transcriber"), "{message}");
        assert!(
            message.contains("llm_api_key must be configured"),
            "{message}"
        );
    }

    #[tokio::test]
    async fn transcriber_is_cached_across_calls() {
        let cm = cm_with_provider("openai");
        let first = cm.transcriber().await.expect("first call").unwrap();
        let second = cm.transcriber().await.expect("second call").unwrap();
        // Both calls return an Arc pointing to the same allocation.
        assert!(Arc::ptr_eq(&first, &second), "transcriber should be cached");
    }

    // -- resolved graph/vector Postgres URL / PgGraph provider dispatch -------

    #[cfg(feature = "pggraph")]
    #[test]
    fn resolved_graph_url_returns_explicit_url_as_is() {
        let settings = Settings {
            sections: [(
                "graph.url".to_string(),
                serde_json::json!("postgres://user:pw@myhost:5432/graphs".to_string()),
            )]
            .into(),
            ..Settings::default()
        };
        let url = settings
            .resolved_graph_postgres_url()
            .expect("should succeed with full URL");
        assert_eq!(url, "postgres://user:pw@myhost:5432/graphs");
    }

    #[cfg(feature = "pggraph")]
    #[test]
    fn resolved_graph_url_builds_from_graph_creds() {
        let settings = Settings {
            sections: [
                (
                    "graph.host".to_string(),
                    serde_json::json!("graphhost".to_string()),
                ),
                ("graph.port".to_string(), serde_json::json!(5432)),
                (
                    "graph.name".to_string(),
                    serde_json::json!("mygraph".to_string()),
                ),
                (
                    "graph.username".to_string(),
                    serde_json::json!("guser".to_string()),
                ),
                (
                    "graph.password".to_string(),
                    serde_json::json!("gpass".to_string()),
                ),
            ]
            .into(),
            ..Settings::default()
        };
        let url = settings
            .resolved_graph_postgres_url()
            .expect("should build from graph creds");
        assert!(url.contains("guser"), "URL should contain username");
        assert!(url.contains("graphhost"), "URL should contain host");
        assert!(url.contains("mygraph"), "URL should contain db name");
    }

    #[cfg(feature = "pggraph")]
    #[test]
    fn resolved_graph_url_falls_back_to_relational_creds() {
        let settings = Settings {
            sections: [
                (
                    "relational.host".to_string(),
                    serde_json::json!("relhost".to_string()),
                ),
                ("relational.port".to_string(), serde_json::json!(5432)),
                (
                    "relational.name".to_string(),
                    serde_json::json!("reldb".to_string()),
                ),
                (
                    "relational.username".to_string(),
                    serde_json::json!("reluser".to_string()),
                ),
                (
                    "relational.password".to_string(),
                    serde_json::json!("relpass".to_string()),
                ),
            ]
            .into(),
            ..Settings::default()
        };
        let url = settings
            .resolved_graph_postgres_url()
            .expect("should fall back to relational creds");
        assert!(
            url.contains("reluser"),
            "URL should contain relational username"
        );
        assert!(
            url.contains("relhost"),
            "URL should contain relational host"
        );
        assert!(
            url.contains("reldb"),
            "URL should contain relational db name"
        );
    }

    #[cfg(feature = "pggraph")]
    #[test]
    fn resolved_graph_url_errors_when_no_creds() {
        let settings = Settings {
            sections: [
                (
                    "relational.host".to_string(),
                    serde_json::json!(String::new()),
                ),
                (
                    "relational.name".to_string(),
                    serde_json::json!(String::new()),
                ),
                (
                    "relational.username".to_string(),
                    serde_json::json!(String::new()),
                ),
            ]
            .into(),
            ..Settings::default()
        };
        let result = settings.resolved_graph_postgres_url();
        assert!(result.is_err(), "should error when no creds available");
    }

    #[tokio::test]
    async fn init_graph_db_rejects_unsupported_provider() {
        let settings = Settings {
            sections: [(
                "graph.provider".to_string(),
                serde_json::json!("neo4j".to_string()),
            )]
            .into(),
            ..Settings::default()
        };
        let cm = ComponentManager::new(ConfigManager::new(settings));
        let result = cm.graph_db().await;
        assert!(result.is_err());
        let err_msg = match result {
            Err(e) => e.to_string(),
            Ok(_) => panic!("expected error"),
        };
        assert!(
            err_msg.contains("neo4j"),
            "error message should name the unsupported provider: {err_msg}"
        );
    }

    // -- Mock LLM factory wiring (MOCK_LLM / COGNEE_RECORD_LLM) ----------------

    /// Write a minimal valid cassette to a temp file and return (dir, path).
    #[cfg(feature = "mock-llm")]
    fn write_cassette() -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("cassette.json");
        let body = r#"{"version":1,"model":"mock-model","entries":{}}"#;
        std::fs::write(&path, body).expect("write cassette");
        (dir, path)
    }

    #[cfg(feature = "mock-llm")]
    #[tokio::test]
    async fn init_llm_uses_replay_mock_when_llm_mock_set_without_api_key() {
        let (_dir, cassette) = write_cassette();
        let settings = Settings {
            sections: [
                ("llm.mock".to_string(), serde_json::json!(true)),
                (
                    "llm.cassette".to_string(),
                    serde_json::json!(cassette.to_string_lossy().into_owned()),
                ),
                ("llm.api_key".to_string(), serde_json::json!(String::new())),
            ]
            .into(),
            ..Settings::default()
        };
        let cm = ComponentManager::new(ConfigManager::new(settings));
        let llm = cm.llm().await.expect("mock llm should initialize offline");
        assert_eq!(
            llm.model(),
            "mock-model",
            "replay mock reports cassette model"
        );
        let resp = llm
            .generate(
                vec![cognee_llm::Message {
                    role: cognee_llm::MessageRole::User,
                    content: "hello".to_string(),
                }],
                None,
            )
            .await
            .expect("offline generate should succeed");
        assert_eq!(resp.model, "mock-model");
    }

    #[cfg(feature = "mock-llm")]
    #[tokio::test]
    async fn init_llm_selects_mock_when_provider_is_mock() {
        let (_dir, cassette) = write_cassette();
        let settings = Settings {
            sections: [
                (
                    "llm.provider".to_string(),
                    serde_json::json!("mock".to_string()),
                ),
                (
                    "llm.cassette".to_string(),
                    serde_json::json!(cassette.to_string_lossy().into_owned()),
                ),
                ("llm.api_key".to_string(), serde_json::json!(String::new())),
            ]
            .into(),
            ..Settings::default()
        };
        let cm = ComponentManager::new(ConfigManager::new(settings));
        let llm = cm
            .llm()
            .await
            .expect("provider=mock should initialize offline");
        assert_eq!(llm.model(), "mock-model");
    }

    #[tokio::test]
    async fn llm_without_an_api_key_is_unavailable_but_builds() {
        let settings = Settings {
            sections: [
                ("llm.provider".to_string(), serde_json::json!("openai")),
                ("llm.api_key".to_string(), serde_json::json!("")),
            ]
            .into(),
            ..Settings::default()
        };
        let cm = ComponentManager::new(ConfigManager::new(settings));
        assert!(
            !cm.llm_available()
                .await
                .expect("openai is a built-in provider")
        );
        cm.llm()
            .await
            .expect("a missing key should not fail the build");
    }

    #[cfg(feature = "mock-llm")]
    #[tokio::test]
    async fn init_llm_errors_when_mock_set_but_cassette_empty() {
        let settings = Settings {
            sections: [
                ("llm.mock".to_string(), serde_json::json!(true)),
                ("llm.cassette".to_string(), serde_json::json!(String::new())),
            ]
            .into(),
            ..Settings::default()
        };
        let cm = ComponentManager::new(ConfigManager::new(settings));
        let err = match cm.llm().await {
            Err(e) => e,
            Ok(_) => panic!("empty cassette must error"),
        };
        assert!(
            err.to_string().contains("MOCK_LLM_CASSETTE"),
            "error should mention the missing cassette env: {err}"
        );
    }

    #[cfg(feature = "mock-llm")]
    #[tokio::test]
    async fn init_llm_wraps_real_adapter_in_recorder_when_record_path_set() {
        let dir = tempfile::tempdir().expect("tempdir");
        let record_path = dir.path().join("recorded.json");
        let settings = Settings {
            sections: [
                (
                    "llm.provider".to_string(),
                    serde_json::json!("openai".to_string()),
                ),
                (
                    "llm.api_key".to_string(),
                    serde_json::json!("sk-test".to_string()),
                ),
                (
                    "llm.model".to_string(),
                    serde_json::json!("gpt-4o-mini".to_string()),
                ),
                (
                    "llm.record_path".to_string(),
                    serde_json::json!(record_path.to_string_lossy().into_owned()),
                ),
            ]
            .into(),
            ..Settings::default()
        };
        let cm = ComponentManager::new(ConfigManager::new(settings));
        let llm = cm
            .llm()
            .await
            .expect("recording wrap should initialize without network");
        assert_eq!(
            llm.model(),
            "gpt-4o-mini",
            "recorder delegates model() to the wrapped adapter"
        );
    }

    // ---- embedded stores across configuration changes ---------------------

    /// A hermetic manager whose stores live under `root`: Ladybug graph,
    /// brute-force vectors, SQLite, mock embeddings.
    #[cfg(feature = "ladybug")]
    fn store_manager(root: &std::path::Path, access_control: bool) -> ComponentManager {
        let mut settings = Settings::default();
        settings.overlay_from(
            &cognee_config_core::MapEnv::new()
                .with(
                    "ENABLE_BACKEND_ACCESS_CONTROL",
                    if access_control { "true" } else { "false" },
                )
                .with("GRAPH_DATABASE_PROVIDER", "ladybug")
                .with("VECTOR_DB_PROVIDER", "brute-force")
                .with("EMBEDDING_PROVIDER", "mock")
                .with("COGNEE_SKIP_PREFLIGHT", "true"),
        );
        let cm = ComponentManager::new(ConfigManager::new(settings));
        cm.config()
            .set_system_root_directory(&root.to_string_lossy());
        cm.config()
            .set(
                "relational_db_url",
                serde_json::json!(format!(
                    "sqlite:{}?mode=rwc",
                    root.join("cognee.db").display()
                )),
            )
            .unwrap();
        cm
    }

    /// An unrelated setter call while an operation holds the graph (an
    /// Android background improve holds it for 30-90 s) must neither fail
    /// with STORE_IN_USE nor leave the slot empty: the store is unchanged, so
    /// the same engine keeps being served.
    #[cfg(feature = "ladybug")]
    #[tokio::test(flavor = "multi_thread")]
    async fn an_unrelated_config_change_keeps_a_store_an_operation_holds() {
        let root = tempfile::tempdir().unwrap();
        let cm = store_manager(root.path(), false);
        let in_flight = cm.graph_db().await.unwrap();
        cm.config()
            .set("monitoring_tool", serde_json::json!("none"))
            .unwrap();
        let after = cm.graph_db().await.expect("no STORE_IN_USE");
        assert!(Arc::ptr_eq(&in_flight, &after), "the same engine is kept");
        in_flight.is_empty().await.expect("and it was never closed");
        drop((in_flight, after));
        cm.close().await;
    }

    /// A replacement that fails to build (a bad provider) leaves the healthy
    /// store in place and open; fixing the setting brings it straight back.
    #[cfg(feature = "ladybug")]
    #[tokio::test(flavor = "multi_thread")]
    async fn a_failed_rebuild_keeps_the_old_store() {
        let root = tempfile::tempdir().unwrap();
        let cm = store_manager(root.path(), false);
        let before = cm.graph_db().await.unwrap();
        before
            .add_node_raw(serde_json::json!({"id": "n1", "name": "N", "type": "T"}))
            .await
            .unwrap();

        cm.config()
            .set(
                "graph_database_provider",
                serde_json::json!("no-such-provider"),
            )
            .unwrap();
        assert!(cm.graph_db().await.is_err(), "the bad provider is reported");
        assert!(
            before.has_node("n1").await.unwrap(),
            "the old store was neither closed nor dropped"
        );

        cm.config()
            .set("graph_database_provider", serde_json::json!("ladybug"))
            .unwrap();
        let after = cm.graph_db().await.unwrap();
        assert!(
            Arc::ptr_eq(&before, &after),
            "the kept store is served again"
        );
        drop((before, after));
        cm.close().await;
    }

    /// `VECTOR_COLLECTION_DIMENSIONS` on a store that cannot apply it, or
    /// malformed, refuses the vector engine (Python's
    /// `CollectionVectorLengthSettingError` at start-up), from the env and
    /// from a setter alike; emptying it builds the store again.
    #[cfg(feature = "ladybug")]
    #[tokio::test(flavor = "multi_thread")]
    async fn collection_dimensions_refuse_a_vector_store_that_cannot_apply_them() {
        let root = tempfile::tempdir().unwrap();
        let mut settings = Settings::default();
        settings.overlay_from(
            &cognee_config_core::MapEnv::new()
                .with("VECTOR_DB_PROVIDER", "brute-force")
                .with("EMBEDDING_PROVIDER", "mock")
                .with("COGNEE_SKIP_PREFLIGHT", "true")
                .with("VECTOR_COLLECTION_DIMENSIONS", "{oops"),
        );
        let cm = ComponentManager::new(ConfigManager::new(settings));
        cm.config()
            .set_system_root_directory(&root.path().to_string_lossy());
        let error = cm.vector_db().await.err().expect("malformed is refused");
        assert!(
            error.to_string().contains("must be a JSON object"),
            "{error}"
        );

        cm.config()
            .set(
                "vector_collection_dimensions",
                serde_json::json!({"Entity_name": 8}),
            )
            .unwrap();
        let error = cm.vector_db().await.err().expect("brute-force refuses it");
        assert!(
            error
                .to_string()
                .contains("the 'brute-force' vector store does not support"),
            "{error}"
        );

        cm.config()
            .set("vector_collection_dimensions", serde_json::json!({}))
            .unwrap();
        cm.vector_db()
            .await
            .expect("an empty setting builds the store");
        cm.close().await;
    }

    /// [`store_manager`] with a LanceDB vector store, the system root at
    /// `root/sys`, and both stores at explicit paths outside it (so the
    /// system root is not part of their location, and a new system root
    /// does not move them).
    #[cfg(all(feature = "ladybug", feature = "lancedb"))]
    fn lance_manager(root: &std::path::Path, access_control: bool) -> ComponentManager {
        let cm = store_manager(root, access_control);
        cm.config()
            .set_system_root_directory(&root.join("sys").to_string_lossy());
        let stores = root.join("stores");
        for (key, value) in [
            ("vector_db_provider", serde_json::json!("lancedb")),
            (
                "graph_file_path",
                serde_json::json!(stores.join("graph").display().to_string()),
            ),
            (
                "vector_db_url",
                serde_json::json!(stores.join("vectors.lance").display().to_string()),
            ),
        ] {
            cm.config().set(key, value).unwrap();
        }
        cm
    }

    /// Neither store slot holds a pending change: the last change kept the
    /// engine because its fingerprint is unchanged, not because a rebuild was
    /// refused STORE_IN_USE and parked as pending (which also keeps serving
    /// the same engine, so `Arc::ptr_eq` alone cannot tell the two apart).
    #[cfg(feature = "ladybug")]
    async fn assert_no_pending(cm: &ComponentManager, after: &str) {
        let graph = cm.graph_db.read().await;
        assert_eq!(
            graph.as_ref().map(|slot| slot.pending.clone()),
            Some(None),
            "graph slot after {after}"
        );
        if let Some(vector) = &*cm.vector_db.read().await {
            assert_eq!(vector.pending, None, "vector slot after {after}");
        }
    }

    /// A key the adapters do not read — another `graph.*` / `vector.*` key,
    /// or the system root next to explicit store paths — keeps both open
    /// engines: no rebuild, so no second open of their files.
    #[cfg(all(feature = "ladybug", feature = "lancedb"))]
    #[tokio::test(flavor = "multi_thread")]
    async fn keys_the_embedded_stores_do_not_read_keep_them() {
        let root = tempfile::tempdir().unwrap();
        let other_root = tempfile::tempdir().unwrap();
        let cm = lance_manager(root.path(), false);
        let graph = cm.graph_db().await.unwrap();
        let vector = cm.vector_db().await.unwrap();
        for (key, value) in [
            ("graph_database_name", serde_json::json!("unused")),
            ("graph_database_url", serde_json::json!("bolt://unused")),
            ("vector_db_name", serde_json::json!("unused")),
            ("vector_db_port", serde_json::json!(4321)),
        ] {
            cm.config().set(key, value).unwrap();
            assert!(Arc::ptr_eq(&graph, &cm.graph_db().await.unwrap()), "{key}");
            assert!(
                Arc::ptr_eq(&vector, &cm.vector_db().await.unwrap()),
                "{key}"
            );
            assert_no_pending(&cm, key).await;
        }
        cm.config()
            .set_system_root_directory(&other_root.path().to_string_lossy());
        assert!(Arc::ptr_eq(&graph, &cm.graph_db().await.unwrap()));
        assert!(Arc::ptr_eq(&vector, &cm.vector_db().await.unwrap()));
        assert_no_pending(&cm, "system_root_directory").await;
        drop((graph, vector));
        cm.close().await;
    }

    /// `ladybug` and `kuzu` open one file the same way: switching between
    /// them on one path is the same store, not a second open of it.
    #[cfg(feature = "ladybug")]
    #[tokio::test(flavor = "multi_thread")]
    async fn the_ladybug_and_kuzu_ids_are_one_store() {
        let root = tempfile::tempdir().unwrap();
        let cm = store_manager(root.path(), false);
        let graph = cm.graph_db().await.unwrap();
        cm.config()
            .set("graph_database_provider", serde_json::json!("kuzu"))
            .unwrap();
        assert!(Arc::ptr_eq(&graph, &cm.graph_db().await.unwrap()));
        assert_no_pending(&cm, "graph_database_provider").await;
        drop(graph);
        cm.close().await;
    }

    /// A LanceDB option (`vector.collection_dimensions`) changes on the same
    /// directory while an operation holds the store: served on, the change
    /// pending (no STORE_IN_USE against itself), and applied once the store
    /// is let go of.
    #[cfg(all(feature = "ladybug", feature = "lancedb"))]
    #[tokio::test(flavor = "multi_thread")]
    async fn a_same_path_lancedb_option_change_applies_when_next_opened() {
        let root = tempfile::tempdir().unwrap();
        let cm = lance_manager(root.path(), false);
        let in_flight = cm.vector_db().await.unwrap();
        cm.config()
            .set(
                "vector_collection_dimensions",
                serde_json::json!({"Entity_name": 8}),
            )
            .unwrap();
        let served = cm.vector_db().await.expect("no STORE_IN_USE");
        assert!(Arc::ptr_eq(&in_flight, &served), "no second instance");
        assert!(
            cm.vector_db
                .read()
                .await
                .as_ref()
                .is_some_and(|slot| slot.pending.is_some()),
            "the change is recorded as pending"
        );
        let weak = Arc::downgrade(&in_flight);
        drop((in_flight, served));

        cm.release().await;
        let reopened = cm.vector_db().await.unwrap();
        assert!(weak.upgrade().is_none(), "the old engine was let go of");
        reopened.list_collections().await.unwrap();
        drop(reopened);
        cm.close().await;
    }

    /// Two handles on one LanceDB directory: the second is refused
    /// STORE_IN_USE, and gets it once the first is closed.
    #[cfg(all(feature = "ladybug", feature = "lancedb"))]
    #[tokio::test(flavor = "multi_thread")]
    async fn a_second_handle_on_one_lancedb_store_is_refused() {
        let root = tempfile::tempdir().unwrap();
        let first = lance_manager(root.path(), false);
        let second = lance_manager(root.path(), false);
        let held = first.vector_db().await.unwrap();
        match second.vector_db().await {
            Err(ComponentError::StoreInUse(in_use)) => {
                assert_eq!(in_use.store(), "lancedb vector");
                assert!(in_use.path().ends_with("vectors.lance"), "{in_use}");
            }
            Err(e) => panic!("expected STORE_IN_USE, got {e}"),
            Ok(_) => panic!("a second handle must not open the store"),
        }
        drop(held);
        first.close().await;
        second
            .vector_db()
            .await
            .expect("free once the first handle is closed");
        second.close().await;
    }

    const LOG_CHILD_ROOT: &str = "COGNEE_TEST_STORE_REFUSAL_LOG_ROOT";

    /// The child half of [`a_parked_option_change_logs_no_refusal`], run in
    /// a process of its own for its global log subscriber.
    #[cfg(all(feature = "ladybug", feature = "lancedb"))]
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "run by a_parked_option_change_logs_no_refusal in a child process"]
    #[allow(
        clippy::disallowed_methods,
        reason = "test-only: the parent test passes the root to its child process"
    )]
    async fn store_refusal_log_child() {
        let Ok(root) = std::env::var(LOG_CHILD_ROOT) else {
            return;
        };
        cognee_test_utils::child_process::init_child_log();
        let root = std::path::PathBuf::from(root);
        // A same-path option change on a warm handle: parked as pending.
        let cm = lance_manager(&root, false);
        let held = cm.vector_db().await.unwrap();
        cm.config()
            .set(
                "vector_collection_dimensions",
                serde_json::json!({"Entity_name": 8}),
            )
            .unwrap();
        cm.vector_db().await.expect("parked, not refused");
        // A second handle on the store: a genuine refusal.
        let other = lance_manager(&root, false);
        let refused = matches!(other.vector_db().await, Err(ComponentError::StoreInUse(_)));
        println!("CHILD:REFUSED {refused}");
        drop(held);
        cm.close().await;
        other.close().await;
    }

    /// The rebuild a same-path option change parks as pending is refused
    /// by the slot's own store, and that refusal is not logged as a
    /// misconfiguration ("use one handle per store"); a second handle's
    /// genuine refusal is logged, exactly once.
    #[cfg(all(feature = "ladybug", feature = "lancedb"))]
    #[test]
    fn a_parked_option_change_logs_no_refusal() {
        use cognee_test_utils::child_process;
        let root = tempfile::tempdir().unwrap();
        let (line, output) = child_process::run_ignored_test(
            "component_manager::tests::store_refusal_log_child",
            (LOG_CHILD_ROOT, root.path().as_os_str()),
        );
        assert_eq!(line, "CHILD:REFUSED true", "{output}");
        let refusals = child_process::warn_lines(&output, &["refused a second open"]);
        assert_eq!(refusals.len(), 1, "{output}");
        assert!(refusals[0].contains("lancedb vector"), "{output}");
        let parked = child_process::warn_lines(&output, &["applies when the store is next opened"]);
        assert_eq!(parked.len(), 1, "{output}");
    }

    /// Per-dataset storage from two handles on one dataset: the second
    /// handle's open of the dataset's store is refused, not opened twice.
    #[cfg(all(feature = "ladybug", feature = "lancedb"))]
    #[tokio::test(flavor = "multi_thread")]
    async fn per_dataset_storage_from_two_handles_on_one_dataset_is_refused() {
        let root = tempfile::tempdir().unwrap();
        let first = lance_manager(root.path(), true);
        let second = lance_manager(root.path(), true);
        let owner = uuid::Uuid::new_v4();
        let dataset = cognee_models::Dataset::new("ds".into(), owner, None, uuid::Uuid::new_v4());
        let id = dataset.id;
        let db = first.database().await.unwrap();
        cognee_database::IngestDb::create_dataset(&*db, dataset)
            .await
            .unwrap();

        let graph = first.graph_db().await.unwrap();
        let vector = first.vector_db().await.unwrap();
        cognee_models::dataset_scope::with_dataset(id, graph.is_empty())
            .await
            .unwrap();
        cognee_models::dataset_scope::with_dataset(id, vector.list_collections())
            .await
            .unwrap();

        let their_graph = second.graph_db().await.unwrap();
        let error = cognee_models::dataset_scope::with_dataset(id, their_graph.is_empty())
            .await
            .expect_err("the dataset's graph is open in the first handle");
        assert!(
            matches!(error, cognee_graph::GraphDBError::StoreInUse(_)),
            "{error}"
        );
        let their_vector = second.vector_db().await.unwrap();
        let error = cognee_models::dataset_scope::with_dataset(id, their_vector.list_collections())
            .await
            .expect_err("the dataset's vectors are open in the first handle");
        assert!(
            matches!(error, cognee_vector::VectorDBError::StoreInUse(_)),
            "{error}"
        );
        drop((graph, vector, their_graph, their_vector));
        first.close().await;
        second.close().await;
    }

    /// The store's own location changes: the new store is built first, and
    /// the old one is closed once nobody uses it — or, while an operation
    /// still holds it, tracked so that `close()` still checkpoints it.
    #[cfg(feature = "ladybug")]
    #[tokio::test(flavor = "multi_thread")]
    async fn a_moved_store_retires_the_old_engine_without_orphaning_it() {
        let root = tempfile::tempdir().unwrap();
        let cm = store_manager(root.path(), false);
        let old = cm.graph_db().await.unwrap();
        cm.config()
            .set(
                "graph_file_path",
                serde_json::json!(root.path().join("moved").display().to_string()),
            )
            .unwrap();
        let new = cm.graph_db().await.unwrap();
        assert!(!Arc::ptr_eq(&old, &new), "a new store at the new path");
        old.is_empty()
            .await
            .expect("the old store stays usable while an operation holds it");
        assert!(cm.has_cached_components());

        drop(new);
        cm.close().await;
        assert!(
            old.is_empty().await.is_err(),
            "close() reaches the retired store an operation still held"
        );
    }

    /// The store's options change on the same path while an operation holds
    /// it: it keeps being served (no second instance, no empty slot), and the
    /// change lands on the first access after the operation lets go.
    #[cfg(feature = "ladybug")]
    #[tokio::test(flavor = "multi_thread")]
    async fn a_same_path_store_change_applies_when_the_store_is_next_opened() {
        let root = tempfile::tempdir().unwrap();
        let cm = store_manager(root.path(), false);
        let in_flight = cm.graph_db().await.unwrap();
        cm.config()
            .set("graph.ladybug.max_db_size", serde_json::json!(1u64 << 33))
            .unwrap();
        let served = cm.graph_db().await.expect("no STORE_IN_USE");
        assert!(Arc::ptr_eq(&in_flight, &served), "no second instance");
        drop(served);
        // Not retried on every access: the same engine, without a rebuild.
        let again = cm.graph_db().await.unwrap();
        assert!(Arc::ptr_eq(&in_flight, &again));
        drop((in_flight, again));

        // Once the store is let go of, the next open uses the new option.
        let weak = {
            let current = cm.graph_db().await.unwrap();
            Arc::downgrade(&current)
        };
        cm.release().await;
        let reopened = cm.graph_db().await.unwrap();
        assert!(
            weak.upgrade().is_none(),
            "the old engine was closed and dropped"
        );
        reopened.is_empty().await.unwrap();
        drop(reopened);
        cm.close().await;
    }

    /// `release()` while an operation holds the graph (an Android Activity
    /// destroyed during a background improve): the next access takes the
    /// held engine back instead of failing STORE_IN_USE on its own store.
    #[cfg(feature = "ladybug")]
    #[tokio::test(flavor = "multi_thread")]
    async fn a_store_released_while_held_is_taken_back() {
        let root = tempfile::tempdir().unwrap();
        let cm = store_manager(root.path(), false);
        let in_flight = cm.graph_db().await.unwrap();
        cm.release().await;
        let after = cm
            .graph_db()
            .await
            .expect("no STORE_IN_USE after release()");
        assert!(
            Arc::ptr_eq(&in_flight, &after),
            "the held engine is re-adopted"
        );
        drop((in_flight, after));
        cm.close().await;
    }

    /// A new location that another holder has open is that holder's: the
    /// refusal surfaces as STORE_IN_USE, nothing of ours is closed or
    /// reopened, and the old engine stays in the slot.
    #[cfg(feature = "ladybug")]
    #[tokio::test(flavor = "multi_thread")]
    async fn a_collision_with_another_holder_surfaces_without_churn() {
        let root = tempfile::tempdir().unwrap();
        let other_root = tempfile::tempdir().unwrap();
        let cm = store_manager(root.path(), false);
        let other = store_manager(other_root.path(), false);
        let theirs = other.graph_db().await.unwrap();
        let ours = cm.graph_db().await.unwrap();

        let their_path = other_root.path().join("graph").display().to_string();
        cm.config()
            .set("graph_file_path", serde_json::json!(their_path))
            .unwrap();
        for _ in 0..3 {
            match cm.graph_db().await {
                Err(ComponentError::StoreInUse(in_use)) => {
                    assert!(in_use.path().ends_with("graph"), "{in_use}");
                }
                Err(e) => panic!("expected STORE_IN_USE, got {e}"),
                Ok(_) => panic!("must not open or adopt another holder's store"),
            }
        }
        ours.is_empty().await.expect("our store was not closed");
        theirs.is_empty().await.expect("theirs was not touched");

        cm.config()
            .set(
                "graph_file_path",
                serde_json::json!(root.path().join("graph").display().to_string()),
            )
            .unwrap();
        let back = cm.graph_db().await.unwrap();
        assert!(Arc::ptr_eq(&ours, &back), "the slot kept our engine");
        drop((ours, back, theirs));
        cm.close().await;
        other.close().await;
    }

    /// A factory that does not narrow its fingerprint is rebuilt on any
    /// configuration change: an external provider is never left on a stale
    /// engine because it reads an input the built-in list does not know.
    #[cfg(feature = "testing")]
    #[tokio::test]
    async fn an_external_factory_without_a_fingerprint_is_rebuilt_on_any_change() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct Counting(Arc<AtomicUsize>);
        #[async_trait]
        impl cognee_components::GraphDbFactory for Counting {
            fn provider(&self) -> &str {
                "external-graph"
            }
            async fn build(
                &self,
                _ctx: &BackendBuildContext,
            ) -> Result<Arc<dyn GraphDBTrait>, ComponentError> {
                self.0.fetch_add(1, Ordering::SeqCst);
                Ok(Arc::new(cognee_graph::MockGraphDB::new()))
            }
        }

        let builds = Arc::new(AtomicUsize::new(0));
        let mut registry = ComponentRegistry::with_builtins();
        registry.register_graph(Arc::new(Counting(Arc::clone(&builds))));
        let settings = Settings {
            sections: [(
                "graph.provider".to_string(),
                serde_json::json!("external-graph"),
            )]
            .into(),
            ..Settings::default()
        };
        let cm = ComponentManager::with_registry(ConfigManager::new(settings), registry);
        let first = cm.graph_db().await.unwrap();
        cm.config()
            .set("llm_api_key", serde_json::json!("sk-changed"))
            .unwrap();
        let second = cm.graph_db().await.unwrap();
        assert_eq!(
            builds.load(Ordering::SeqCst),
            2,
            "rebuilt on an input it may read"
        );
        assert!(!Arc::ptr_eq(&first, &second));
    }

    /// With per-dataset storage, an unrelated setter call must not close the
    /// dataset engines the (kept) storage still hands out.
    #[cfg(all(feature = "ladybug", feature = "testing"))]
    #[tokio::test(flavor = "multi_thread")]
    async fn per_dataset_engines_survive_an_unrelated_config_change() {
        let root = tempfile::tempdir().unwrap();
        let cm = store_manager(root.path(), true);
        let owner = uuid::Uuid::new_v4();
        let dataset = cognee_models::Dataset::new("ds".into(), owner, None, uuid::Uuid::new_v4());
        let id = dataset.id;
        let db = cm.database().await.unwrap();
        cognee_database::IngestDb::create_dataset(&*db, dataset)
            .await
            .unwrap();
        let graph = cm.graph_db().await.unwrap();
        cognee_models::dataset_scope::with_dataset(
            id,
            graph.add_node_raw(serde_json::json!({"id": "n1", "name": "N", "type": "T"})),
        )
        .await
        .unwrap();
        drop(graph);

        cm.config()
            .set("monitoring_tool", serde_json::json!("none"))
            .unwrap();
        let graph = cm.graph_db().await.unwrap();
        assert!(
            cognee_models::dataset_scope::with_dataset(id, graph.has_node("n1"))
                .await
                .expect("the bound dataset engine is still open"),
        );
        drop(graph);
        cm.close().await;
    }

    /// A store-tuning option (`graph.ladybug.max_db_size`) changes while an
    /// operation still holds a dataset's engine: the per-dataset storage is
    /// kept, so the dataset stays usable instead of every access failing
    /// STORE_IN_USE against the old storage's still-open engine.
    #[cfg(all(feature = "ladybug", feature = "testing"))]
    #[tokio::test(flavor = "multi_thread")]
    async fn per_dataset_storage_survives_a_store_tuning_change_while_held() {
        let root = tempfile::tempdir().unwrap();
        let cm = store_manager(root.path(), true);
        let owner = uuid::Uuid::new_v4();
        let dataset = cognee_models::Dataset::new("ds".into(), owner, None, uuid::Uuid::new_v4());
        let id = dataset.id;
        let db = cm.database().await.unwrap();
        cognee_database::IngestDb::create_dataset(&*db, dataset)
            .await
            .unwrap();
        let in_flight = cm.graph_db().await.unwrap();
        cognee_models::dataset_scope::with_dataset(
            id,
            in_flight.add_node_raw(serde_json::json!({"id": "n1", "name": "N", "type": "T"})),
        )
        .await
        .unwrap();

        cm.config()
            .set("graph.ladybug.max_db_size", serde_json::json!(1u64 << 33))
            .unwrap();
        let graph = cm.graph_db().await.unwrap();
        assert!(
            cognee_models::dataset_scope::with_dataset(id, graph.has_node("n1"))
                .await
                .expect("no STORE_IN_USE while the old engine is held"),
        );
        drop((graph, in_flight));
        cm.close().await;
    }
}
