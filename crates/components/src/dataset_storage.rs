//! Per-dataset storage (`ENABLE_BACKEND_ACCESS_CONTROL`): every dataset gets
//! its own graph and vector database, provisioned by a
//! [`DatasetDatabaseHandler`] and recorded in the `dataset_database` table.
//!
//! [`DatasetStorage`] is the resolver behind the routing engines
//! ([`cognee_graph::DatasetRoutedGraphDB`], [`cognee_vector::DatasetRoutedVectorDB`]):
//! given a dataset it provisions the databases on first use, builds their
//! engines with the configured provider factories, and caches them. It is the
//! Rust counterpart of Python's `set_database_global_context_variables`,
//! `get_or_create_dataset_database` and the handlers' `delete_dataset`. See
//! `docs/design/per-dataset-storage.md`.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use chrono::Utc;
use serde_json::{Map, Value};
use tokio::sync::OnceCell;
use uuid::Uuid;

use cognee_database::{
    DatabaseError, DatasetDatabaseRecord, DatasetStorageLifecycle, RelationalDb,
};
use cognee_graph::{
    DatasetGraphResolver, DatasetRoutedGraphDB, GraphDBError, GraphDBResult, GraphDBTrait,
};
use cognee_vector::{
    DatasetRoutedVectorDB, DatasetVectorResolver, VectorDB, VectorDBError, VectorDBResult,
};

use crate::context::BackendBuildContext;
use crate::error::ComponentError;
use crate::reembed_state::DatasetReembedIncomplete;
use crate::traits::{GraphDbFactory, VectorDbFactory};

/// The connection-info key recording the embedding model a dataset was built
/// with (Python `ensure_embedding_model_matches.MODEL_KEY`).
pub const EMBEDDING_MODEL_KEY: &str = "embedding_model";
/// The connection-info key recording the embedding width a dataset was built
/// with (Python `ensure_embedding_model_matches.DIMENSIONS_KEY`).
pub const EMBEDDING_DIMENSIONS_KEY: &str = "embedding_dimensions";

/// Which store a [`DatasetDatabaseHandler`] provisions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HandlerKind {
    Graph,
    Vector,
}

impl HandlerKind {
    fn label(self) -> &'static str {
        match self {
            HandlerKind::Graph => "graph",
            HandlerKind::Vector => "vector",
        }
    }
}

/// One handler's half of a `dataset_database` row: where its database lives.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct HandlerRecord {
    pub provider: String,
    pub database_name: String,
    pub database_url: Option<String>,
    pub database_key: Option<String>,
    /// Host, port, schema — never a plaintext credential: the handler fills
    /// those in from the live configuration in
    /// [`DatasetDatabaseHandler::dataset_context`].
    pub connection_info: Map<String, Value>,
}

impl HandlerRecord {
    /// A string field of the connection info.
    pub fn info_str(&self, key: &str) -> Option<&str> {
        self.connection_info.get(key).and_then(Value::as_str)
    }

    fn graph_half(row: &DatasetDatabaseRecord) -> Self {
        Self {
            provider: row.graph_database_provider.clone(),
            database_name: row.graph_database_name.clone(),
            database_url: row.graph_database_url.clone(),
            database_key: row.graph_database_key.clone(),
            connection_info: object(&row.graph_database_connection_info),
        }
    }

    fn vector_half(row: &DatasetDatabaseRecord) -> Self {
        Self {
            provider: row.vector_database_provider.clone(),
            database_name: row.vector_database_name.clone(),
            database_url: row.vector_database_url.clone(),
            database_key: row.vector_database_key.clone(),
            connection_info: object(&row.vector_database_connection_info),
        }
    }
}

fn object(value: &Value) -> Map<String, Value> {
    value.as_object().cloned().unwrap_or_default()
}

/// Provisions, locates and drops one kind of per-dataset database (Python
/// `DatasetDatabaseHandlerInterface`).
///
/// A handler never builds an engine itself: [`dataset_context`](Self::dataset_context)
/// derives the build context of the dataset's database from the base one, and
/// the configured provider's factory builds the engine from it.
///
/// Every name a handler derives must come from the dataset id (and owner), so
/// two concurrent first uses of one dataset provision the same database and
/// the loser of the row insert can use the winner's row.
#[async_trait]
pub trait DatasetDatabaseHandler: Send + Sync {
    /// The handler id (`ladybug`, `pgvector_shared`, …), stored in the row.
    fn name(&self) -> &str;
    /// Graph or vector.
    fn kind(&self) -> HandlerKind;
    /// The provider ids this handler works with.
    fn providers(&self) -> &[&'static str];
    /// Create the dataset's database if needed (idempotent) and describe it.
    async fn create_dataset(
        &self,
        base: &BackendBuildContext,
        dataset_id: Uuid,
        owner_id: Uuid,
    ) -> Result<HandlerRecord, ComponentError>;
    /// The build context of the dataset's database, credentials resolved from
    /// `base` (Python's `resolve_dataset_connection_info` plus the
    /// context-variable binding).
    fn dataset_context(
        &self,
        base: &BackendBuildContext,
        record: &HandlerRecord,
        owner_id: Uuid,
    ) -> Result<BackendBuildContext, ComponentError>;
    /// Drop the dataset's database. Its engines are closed before this runs.
    async fn delete_dataset(
        &self,
        base: &BackendBuildContext,
        record: &HandlerRecord,
        owner_id: Uuid,
    ) -> Result<(), ComponentError>;
    /// Check that the place this handler provisions datasets in is reachable,
    /// without provisioning anything: the embedded databases directory, the
    /// Postgres server, the relational database holding the shared schemas.
    ///
    /// Required, with no default: a handler that cannot say how it is probed
    /// must not report itself healthy. `relational` is the storage's
    /// relational database, for handlers that keep datasets in it.
    ///
    /// `Ok` carries a short description of what was reached (a path, or a
    /// `host:port` — never a URL, which may carry a password); `Err` says why
    /// it is unreachable, equally without credentials. A probe may be called
    /// on every health check, so it must not open a fresh connection per call
    /// or write files.
    async fn probe(
        &self,
        base: &BackendBuildContext,
        relational: &dyn RelationalDb,
    ) -> Result<String, ComponentError>;
}

/// The outcome of [`DatasetStorage::probe`]: one result per selected handler.
#[derive(Debug)]
pub struct StorageProbe {
    /// The graph handler's [`DatasetDatabaseHandler::probe`].
    pub graph: Result<String, ComponentError>,
    /// The vector handler's [`DatasetDatabaseHandler::probe`].
    pub vector: Result<String, ComponentError>,
}

impl StorageProbe {
    /// Whether both handlers reached their storage.
    pub fn is_ok(&self) -> bool {
        self.graph.is_ok() && self.vector.is_ok()
    }
}

/// The handler a provider uses when `graph.dataset_database_handler` is
/// unset, following Python's `graph/config.py:77-90`. A provider without a
/// built-in handler defaults to a handler of its own name, which an adapter
/// crate can register.
pub fn default_graph_handler(provider: &str) -> String {
    match provider {
        "ladybug" => "ladybug".to_string(),
        "kuzu" => "kuzu".to_string(),
        "postgres" | "postgresql" | "postgres_demo" => "postgres_graph".to_string(),
        "mock" => MEMORY_HANDLER.to_string(),
        other => other.to_string(),
    }
}

/// The handler a provider uses when `vector.dataset_database_handler` is
/// unset, following Python's `vector/config.py:49-54`.
pub fn default_vector_handler(provider: &str) -> String {
    match provider {
        "lancedb" => "lancedb".to_string(),
        "pgvector" => "pgvector".to_string(),
        "mock" | "brute-force" => MEMORY_HANDLER.to_string(),
        other => other.to_string(),
    }
}

/// The in-memory handler: every dataset gets a fresh engine from the
/// configured (in-memory) factory, nothing persists. For tests and the
/// `mock` / `brute-force` providers.
pub const MEMORY_HANDLER: &str = "memory";

/// A dataset's bound engines.
struct Bound {
    graph: Arc<dyn GraphDBTrait>,
    vector: Arc<dyn VectorDB>,
}

type BindCell = Arc<OnceCell<Arc<Bound>>>;

/// Whether a bind may provision a dataset that has no row yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Provision {
    Yes,
    No,
}

/// Registered handlers by `(kind, name)`.
pub(crate) type HandlerMap = HashMap<(HandlerKind, String), Arc<dyn DatasetDatabaseHandler>>;

/// Per-dataset storage: provisions each dataset's databases on first use,
/// builds and caches their engines, and drops them with the dataset.
pub struct DatasetStorage {
    base: BackendBuildContext,
    /// [`storage_fingerprint`] of the context this storage was built from.
    fingerprint: String,
    database: Arc<dyn RelationalDb>,
    graph_factory: Arc<dyn GraphDbFactory>,
    vector_factory: Arc<dyn VectorDbFactory>,
    graph_handler: Arc<dyn DatasetDatabaseHandler>,
    vector_handler: Arc<dyn DatasetDatabaseHandler>,
    /// Every registered handler by kind and name: a row keeps the handler
    /// that provisioned it, which a later configuration may no longer select.
    handlers: HandlerMap,
    /// A poisoned lock is recovered: every critical section is a single map
    /// operation, which a panic cannot leave half done.
    bound: Mutex<HashMap<Uuid, BindCell>>,
    /// Per-dataset gates: a bind that has to build engines holds its dataset's
    /// gate shared, a delete holds it exclusively. So no engine is built on a
    /// database being dropped, and a bind waiting on a delete provisions the
    /// dataset afresh once it is gone.
    gates: Mutex<HashMap<Uuid, Arc<tokio::sync::RwLock<()>>>>,
}

impl DatasetStorage {
    /// Assemble per-dataset storage. Fails, like Python's
    /// `multi_user_support_possible`, when a selected handler is not
    /// registered or does not work with the configured provider.
    pub(crate) fn new(
        base: BackendBuildContext,
        database: Arc<dyn RelationalDb>,
        graph_factory: Arc<dyn GraphDbFactory>,
        vector_factory: Arc<dyn VectorDbFactory>,
        graph_handler_name: &str,
        vector_handler_name: &str,
        handlers: HandlerMap,
    ) -> Result<Self, ComponentError> {
        let graph_handler = select_handler(
            &handlers,
            HandlerKind::Graph,
            graph_handler_name,
            &base.graph_provider,
        )?;
        let vector_handler = select_handler(
            &handlers,
            HandlerKind::Vector,
            vector_handler_name,
            &base.vector_provider,
        )?;
        Ok(Self {
            fingerprint: storage_fingerprint(&base),
            base,
            database,
            graph_factory,
            vector_factory,
            graph_handler,
            vector_handler,
            handlers,
            bound: Mutex::new(HashMap::new()),
            gates: Mutex::new(HashMap::new()),
        })
    }

    /// The graph engine to hand out: routes every call to the current
    /// dataset's engine.
    pub fn graph_db(self: &Arc<Self>) -> Arc<dyn GraphDBTrait> {
        Arc::new(DatasetRoutedGraphDB::new(
            Arc::clone(self) as Arc<dyn DatasetGraphResolver>
        ))
    }

    /// The vector engine to hand out: routes every call to the current
    /// dataset's engine.
    pub fn vector_db(self: &Arc<Self>) -> Arc<dyn VectorDB> {
        Arc::new(DatasetRoutedVectorDB::new(
            Arc::clone(self) as Arc<dyn DatasetVectorResolver>
        ))
    }

    /// Whether this storage is what `ctx` would build: the same providers,
    /// locations, credentials, handlers and embedding width. A configuration
    /// change that leaves them alone (an LLM key, a chunk size) keeps the
    /// storage — and its open engines — rather than opening every dataset's
    /// stores a second time beside them.
    pub fn serves(&self, ctx: &BackendBuildContext) -> bool {
        self.fingerprint == storage_fingerprint(ctx)
    }

    /// The names of the selected graph and vector handlers.
    pub fn handler_names(&self) -> (&str, &str) {
        (self.graph_handler.name(), self.vector_handler.name())
    }

    /// How many datasets have their engines open (bound and cached): each
    /// holds one graph and one vector store open until it is deleted or the
    /// storage is torn down.
    pub fn open_dataset_count(&self) -> usize {
        self.bound
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .values()
            .filter(|cell| cell.initialized())
            .count()
    }

    /// Probe the selected graph and vector handlers
    /// ([`DatasetDatabaseHandler::probe`]), concurrently. Provisions nothing.
    pub async fn probe(&self) -> StorageProbe {
        let (graph, vector) = tokio::join!(
            self.graph_handler.probe(&self.base, &*self.database),
            self.vector_handler.probe(&self.base, &*self.database),
        );
        StorageProbe { graph, vector }
    }

    /// The dataset's graph engine, provisioning its databases on first use.
    pub async fn graph_for(
        &self,
        dataset_id: Uuid,
    ) -> Result<Arc<dyn GraphDBTrait>, ComponentError> {
        Ok(Arc::clone(&self.bind(dataset_id).await?.graph))
    }

    /// The dataset's vector engine, provisioning its databases on first use.
    pub async fn vector_for(&self, dataset_id: Uuid) -> Result<Arc<dyn VectorDB>, ComponentError> {
        Ok(Arc::clone(&self.bind(dataset_id).await?.vector))
    }

    /// The dataset's graph engine if the dataset has storage, without
    /// provisioning any: `Ok(None)` when it has no `dataset_database` row, and
    /// then nothing is created (no row, database, schema or directory). A
    /// dataset with a row is bound from it exactly as [`Self::graph_for`]
    /// binds it (same cache, same embedding-width check, same gate). For
    /// read-only callers that must not provision on a look.
    pub async fn existing_graph_for(
        &self,
        dataset_id: Uuid,
    ) -> Result<Option<Arc<dyn GraphDBTrait>>, ComponentError> {
        Ok(self
            .bind_existing(dataset_id)
            .await?
            .map(|bound| Arc::clone(&bound.graph)))
    }

    /// The vector twin of [`Self::existing_graph_for`].
    pub async fn existing_vector_for(
        &self,
        dataset_id: Uuid,
    ) -> Result<Option<Arc<dyn VectorDB>>, ComponentError> {
        Ok(self
            .bind_existing(dataset_id)
            .await?
            .map(|bound| Arc::clone(&bound.vector)))
    }

    /// Bind a dataset: its row (provisioned on first use), then its engines.
    /// Concurrent binds of one dataset share one build.
    async fn bind(&self, dataset_id: Uuid) -> Result<Arc<Bound>, ComponentError> {
        self.bind_with(dataset_id, Provision::Yes)
            .await?
            .ok_or_else(|| {
                ComponentError::Config(format!(
                    "dataset {dataset_id} was not bound although provisioning was allowed"
                ))
            })
    }

    /// Bind a dataset that already has a row; `None` when it has none.
    async fn bind_existing(&self, dataset_id: Uuid) -> Result<Option<Arc<Bound>>, ComponentError> {
        self.bind_with(dataset_id, Provision::No).await
    }

    /// [`Self::bind`], provisioning a missing row only with
    /// [`Provision::Yes`]; with [`Provision::No`] a dataset without a row is
    /// `None` and nothing is created.
    async fn bind_with(
        &self,
        dataset_id: Uuid,
        provision: Provision,
    ) -> Result<Option<Arc<Bound>>, ComponentError> {
        if let Some(bound) = self.cached_for(dataset_id) {
            return Ok(Some(bound));
        }
        // Built under the dataset's gate, shared: a delete in progress finishes
        // first, and none starts until this build is cached (and so evictable).
        let gate = self.gate(dataset_id);
        let _building = gate.read().await;
        // A look without provisioning reads the row first, under the gate (so
        // no delete runs between this read and the build), and leaves the
        // cache untouched when there is none.
        let existing = match provision {
            Provision::Yes => None,
            Provision::No => {
                if let Some(bound) = self.cached_for(dataset_id) {
                    return Ok(Some(bound));
                }
                match self
                    .database
                    .get_dataset_database(dataset_id)
                    .await
                    .map_err(db_error)?
                {
                    Some(row) => Some(row),
                    None => return Ok(None),
                }
            }
        };
        let cell = {
            let mut bound = self.bound.lock().unwrap_or_else(PoisonError::into_inner);
            Arc::clone(bound.entry(dataset_id).or_default())
        };
        cell.get_or_try_init(|| async {
            let row = match existing {
                Some(row) => row,
                None => self.get_or_create_row(dataset_id).await?,
            };
            self.check_embedding_model(&row)?;
            self.build_bound(&row).await
        })
        .await
        .cloned()
        .map(Some)
    }

    /// Build the engines of a dataset's row, unchecked and uncached.
    async fn build_bound(&self, row: &DatasetDatabaseRecord) -> Result<Arc<Bound>, ComponentError> {
        let dataset_id = row.dataset_id;
        let owner_id = row.owner_id.ok_or_else(|| {
            ComponentError::Config(format!(
                "dataset_database row of dataset {dataset_id} has no owner_id"
            ))
        })?;
        let graph_handler =
            self.handler(HandlerKind::Graph, &row.graph_dataset_database_handler)?;
        let vector_handler =
            self.handler(HandlerKind::Vector, &row.vector_dataset_database_handler)?;
        let graph_ctx =
            graph_handler.dataset_context(&self.base, &HandlerRecord::graph_half(row), owner_id)?;
        let vector_ctx = vector_handler.dataset_context(
            &self.base,
            &HandlerRecord::vector_half(row),
            owner_id,
        )?;
        let graph = self.graph_factory.build(&graph_ctx).await?;
        let vector = self.vector_factory.build(&vector_ctx).await?;
        tracing::debug!(%dataset_id, "bound per-dataset graph and vector engines");
        Ok(Arc::new(Bound { graph, vector }))
    }

    /// The dataset's row, provisioned on first use (Python
    /// `get_or_create_dataset_database`).
    async fn get_or_create_row(
        &self,
        dataset_id: Uuid,
    ) -> Result<DatasetDatabaseRecord, ComponentError> {
        if let Some(row) = self
            .database
            .get_dataset_database(dataset_id)
            .await
            .map_err(db_error)?
        {
            return Ok(row);
        }
        // Storage is namespaced by the dataset's owner, never by a caller: a
        // grantee's first use provisions the owner's databases (Python #4829).
        let dataset = cognee_database::IngestDb::get_dataset(&*self.database, dataset_id)
            .await
            .map_err(db_error)?
            .ok_or_else(|| {
                ComponentError::Config(format!("Dataset {dataset_id} does not exist."))
            })?;
        let owner_id = dataset.owner_id;

        let graph = self
            .graph_handler
            .create_dataset(&self.base, dataset_id, owner_id)
            .await?;
        let vector = self
            .vector_handler
            .create_dataset(&self.base, dataset_id, owner_id)
            .await?;
        let mut vector_info = vector.connection_info;
        vector_info.insert(
            EMBEDDING_MODEL_KEY.to_string(),
            Value::String(self.base.embedding.model.clone()),
        );
        vector_info.insert(
            EMBEDDING_DIMENSIONS_KEY.to_string(),
            Value::from(self.base.embedding_dimensions),
        );
        let row = DatasetDatabaseRecord {
            dataset_id,
            owner_id: Some(owner_id),
            graph_database_name: graph.database_name,
            vector_database_name: vector.database_name,
            graph_database_provider: graph.provider,
            vector_database_provider: vector.provider,
            graph_dataset_database_handler: self.graph_handler.name().to_string(),
            vector_dataset_database_handler: self.vector_handler.name().to_string(),
            graph_database_url: graph.database_url,
            vector_database_url: vector.database_url,
            graph_database_key: graph.database_key,
            vector_database_key: vector.database_key,
            graph_database_connection_info: Value::Object(graph.connection_info),
            vector_database_connection_info: Value::Object(vector_info),
            cognee_version: Some(format!("cognee-rs {}", env!("CARGO_PKG_VERSION"))),
            migration_revision: None,
            migration_last_error: None,
            created_at: Some(Utc::now()),
            updated_at: None,
        };
        if self
            .database
            .insert_dataset_database(&row)
            .await
            .map_err(db_error)?
        {
            tracing::info!(
                %dataset_id,
                %owner_id,
                graph_handler = self.graph_handler.name(),
                vector_handler = self.vector_handler.name(),
                "provisioned per-dataset storage"
            );
            return Ok(row);
        }
        // Another caller provisioned this dataset between the read and the
        // insert. Names derive from the dataset id, so both created the same
        // databases; the winner's row is the one to use.
        self.database
            .get_dataset_database(dataset_id)
            .await.map_err(db_error)?
            .ok_or_else(|| {
                ComponentError::Config(format!(
                    "dataset_database row of dataset {dataset_id} vanished after a conflicting insert"
                ))
            })
    }

    /// Refuse a dataset built with an embedding width other than the
    /// configured one (Python `ensure_embedding_model_matches`), instead of
    /// failing inside the vector store. A row without a record (written by an
    /// older release) is not checked.
    ///
    /// A dataset whose re-embed has not finished is refused whatever the
    /// configured model ([`DatasetReembedIncomplete`]).
    fn check_embedding_model(&self, row: &DatasetDatabaseRecord) -> Result<(), ComponentError> {
        let info = &row.vector_database_connection_info;
        if let Some(refusal) = DatasetReembedIncomplete::recorded_in(row) {
            return Err(refusal.into());
        }
        let Some(stored) = info.get(EMBEDDING_DIMENSIONS_KEY).and_then(Value::as_u64) else {
            return Ok(());
        };
        let configured = self.base.embedding_dimensions as u64;
        if stored == configured {
            return Ok(());
        }
        let stored_model = info
            .get(EMBEDDING_MODEL_KEY)
            .and_then(Value::as_str)
            .unwrap_or("an unknown model");
        Err(ComponentError::Config(format!(
            "dataset {} was embedded with {stored_model} ({stored} dimensions), but the \
             configured embedding model {} produces {configured}; use the original model or \
             delete and rebuild the dataset",
            row.dataset_id, self.base.embedding.model
        )))
    }

    fn handler(
        &self,
        kind: HandlerKind,
        name: &str,
    ) -> Result<Arc<dyn DatasetDatabaseHandler>, ComponentError> {
        self.handlers
            .get(&(kind, name.to_string()))
            .cloned()
            .ok_or_else(|| {
                ComponentError::Config(format!(
                    "no {} dataset database handler named {name:?} is registered",
                    kind.label()
                ))
            })
    }

    /// The gate of `dataset_id` (see [`Self::gates`](DatasetStorage)).
    fn gate(&self, dataset_id: Uuid) -> Arc<tokio::sync::RwLock<()>> {
        Arc::clone(
            self.gates
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .entry(dataset_id)
                .or_default(),
        )
    }

    /// Take the dataset's engines out of the cache and close them, so its
    /// databases can be dropped (the embedded ones hold file locks). Called
    /// holding the dataset's gate exclusively, so no bind is mid-build.
    async fn evict(&self, dataset_id: Uuid) {
        let cell = {
            self.bound
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&dataset_id)
        };
        if let Some(bound) = cell.and_then(|cell| cell.get().cloned()) {
            if let Err(error) = bound.graph.close().await {
                tracing::warn!(%dataset_id, %error, "closing a dataset's graph engine failed");
            }
            if let Err(error) = bound.vector.close().await {
                tracing::warn!(%dataset_id, %error, "closing a dataset's vector engine failed");
            }
        }
    }

    /// Drop the dataset's databases and its row (Python `delete_dataset`):
    /// the graph database, then the vector database. `Ok(false)` when the
    /// dataset never had per-dataset storage.
    ///
    /// Holds the dataset's gate exclusively throughout: a concurrent first use
    /// waits, then provisions empty databases; an engine a caller obtained
    /// before is closed and fails its next call.
    pub async fn delete_dataset_storage(&self, dataset_id: Uuid) -> Result<bool, ComponentError> {
        let gate = self.gate(dataset_id);
        let _deleting = gate.write().await;
        self.evict(dataset_id).await;
        let Some(row) = self
            .database
            .get_dataset_database(dataset_id)
            .await
            .map_err(db_error)?
        else {
            return Ok(false);
        };
        self.drop_databases(&row).await?;
        self.database
            .delete_dataset_database(dataset_id)
            .await
            .map_err(db_error)?;
        Ok(true)
    }

    /// Drop every dataset's databases and rows (Python `prune_system`'s
    /// `prune_graph_databases` / `prune_vector_databases`). Returns how many
    /// datasets were dropped.
    pub async fn prune(&self) -> Result<usize, ComponentError> {
        let rows = self
            .database
            .list_dataset_databases()
            .await
            .map_err(db_error)?;
        for row in &rows {
            let gate = self.gate(row.dataset_id);
            let _deleting = gate.write().await;
            self.evict(row.dataset_id).await;
            self.drop_databases(row).await?;
            self.database
                .delete_dataset_database(row.dataset_id)
                .await
                .map_err(db_error)?;
        }
        Ok(rows.len())
    }

    async fn drop_databases(&self, row: &DatasetDatabaseRecord) -> Result<(), ComponentError> {
        let owner_id = row.owner_id.unwrap_or_else(Uuid::nil);
        self.handler(HandlerKind::Graph, &row.graph_dataset_database_handler)?
            .delete_dataset(&self.base, &HandlerRecord::graph_half(row), owner_id)
            .await?;
        self.handler(HandlerKind::Vector, &row.vector_dataset_database_handler)?
            .delete_dataset(&self.base, &HandlerRecord::vector_half(row), owner_id)
            .await?;
        Ok(())
    }

    fn cached(&self) -> Vec<Arc<Bound>> {
        self.bound
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .values()
            .filter_map(|cell| cell.get().cloned())
            .collect()
    }

    fn cached_for(&self, dataset_id: Uuid) -> Option<Arc<Bound>> {
        self.bound
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&dataset_id)
            .and_then(|cell| cell.get().cloned())
    }

    /// The embedding model and width this storage records for a dataset
    /// (Python `embedding_model_record`): the configured ones.
    pub fn embedding_record(&self) -> (String, usize) {
        (
            self.base.embedding.model.clone(),
            self.base.embedding_dimensions,
        )
    }

    /// Take a dataset's storage for a re-embed (`cognee::api::reembed_dataset`),
    /// without the embedding-model check a bind makes (Python
    /// `check_embedding_model=False`). `Ok(None)` when the dataset has no
    /// storage: there is nothing to re-embed, and nothing is provisioned.
    ///
    /// The dataset's cached engines are taken out of the cache, not closed:
    /// an operation already holding them keeps them, and the next bind reads
    /// the row again, so it is refused once [`Self::record_reembed`] has
    /// recorded a re-embed. The session holds the dataset's gate exclusively
    /// until [`Self::release_reembed_gate`]: meanwhile a bind waits, so none
    /// opens the store beside the session's engines.
    pub async fn begin_reembed(
        &self,
        dataset_id: Uuid,
    ) -> Result<Option<ReembedSession>, ComponentError> {
        let gate = self.gate(dataset_id).write_owned().await;
        let Some(row) = self
            .database
            .get_dataset_database(dataset_id)
            .await
            .map_err(db_error)?
        else {
            return Ok(None);
        };
        let cached = self
            .bound
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&dataset_id)
            .and_then(|cell| cell.get().cloned());
        let bound = match cached {
            Some(bound) => bound,
            None => self.build_bound(&row).await?,
        };
        Ok(Some(ReembedSession {
            dataset_id,
            bound,
            vector_info: row.vector_database_connection_info,
            gate: Some(gate),
        }))
    }

    /// Merge `merge` into the dataset's recorded vector connection info and
    /// drop the `remove` keys (Python `_record_embedding_model`), in the
    /// table and in `session`'s copy.
    pub async fn record_reembed(
        &self,
        session: &mut ReembedSession,
        merge: Map<String, Value>,
        remove: &[&str],
    ) -> Result<(), ComponentError> {
        let stored = self
            .database
            .update_vector_connection_info(session.dataset_id, merge, remove)
            .await
            .map_err(db_error)?
            .ok_or_else(|| {
                ComponentError::Config(format!(
                    "dataset {} lost its dataset_database row during a re-embed",
                    session.dataset_id
                ))
            })?;
        session.vector_info = stored;
        Ok(())
    }

    /// Let other binds of the dataset read its row again: from here they are
    /// refused while the row records a re-embed.
    pub fn release_reembed_gate(&self, session: &mut ReembedSession) {
        session.gate = None;
    }

    /// End a re-embed session. When the row no longer records a re-embed and
    /// passes the embedding-model check, the session's engines go back into
    /// the cache, as a bind would have built them; otherwise they are closed,
    /// and the next bind is refused or builds them anew.
    pub async fn end_reembed(&self, mut session: ReembedSession) {
        let gate = match session.gate.take() {
            Some(gate) => gate,
            None => self.gate(session.dataset_id).write_owned().await,
        };
        let row = self
            .database
            .get_dataset_database(session.dataset_id)
            .await
            .ok()
            .flatten();
        let usable = row
            .as_ref()
            .is_some_and(|row| self.check_embedding_model(row).is_ok());
        let kept = usable && {
            let mut bound = self.bound.lock().unwrap_or_else(PoisonError::into_inner);
            let cell = bound.entry(session.dataset_id).or_default();
            cell.set(Arc::clone(&session.bound)).is_ok()
        };
        if !kept {
            let dataset_id = session.dataset_id;
            if let Err(error) = session.bound.graph.close().await {
                tracing::warn!(%dataset_id, %error, "closing a dataset's graph engine failed");
            }
            if let Err(error) = session.bound.vector.close().await {
                tracing::warn!(%dataset_id, %error, "closing a dataset's vector engine failed");
            }
        }
        drop(gate);
    }
}

/// A dataset's storage taken for a re-embed ([`DatasetStorage::begin_reembed`]).
/// Hand it back with [`DatasetStorage::end_reembed`].
pub struct ReembedSession {
    dataset_id: Uuid,
    bound: Arc<Bound>,
    vector_info: Value,
    gate: Option<tokio::sync::OwnedRwLockWriteGuard<()>>,
}

impl ReembedSession {
    /// The dataset re-embedded.
    pub fn dataset_id(&self) -> Uuid {
        self.dataset_id
    }

    /// The dataset's own vector engine.
    pub fn vector_db(&self) -> Arc<dyn VectorDB> {
        Arc::clone(&self.bound.vector)
    }

    /// The dataset's recorded vector connection info, as last read or
    /// written: its embedding model and width, and an unfinished re-embed.
    pub fn vector_info(&self) -> &Value {
        &self.vector_info
    }
}

/// What identifies a [`DatasetStorage`] in a build context: the providers,
/// the locations every dataset's stores are derived from, the handlers, the
/// relational database its `dataset_database` rows live in, and the embedding
/// model and width it records and checks per dataset. In memory only: it
/// carries resolved URLs.
///
/// The locations are only what the handlers read: the system root (the
/// embedded handlers' `databases/<owner>` directory) and the Postgres URLs
/// (the Postgres handlers'). Not the shared stores' own `graph_file_path` /
/// `vector_db_url`, which no per-dataset store is derived from: a change of
/// either would otherwise build a second storage that opens every dataset's
/// stores again, refused `StoreInUse` by the first storage's engines.
///
/// Deliberately *not* the store-tuning options (`graph.ladybug.max_db_size`
/// and the rest of the `graph.*` / `vector.*` sections). A new storage opens
/// every dataset's stores again, and while an operation still holds the old
/// storage's engine on a dataset each such open is refused `StoreInUse`, with
/// no take-back path here as the shared store slots have. So a tuning change
/// keeps the storage and applies when a dataset's store is next opened, the
/// same rule the shared slots follow for a same-path option change.
fn storage_fingerprint(ctx: &BackendBuildContext) -> String {
    let graph = ctx.section::<crate::sections::GraphConfig>();
    let vector = ctx.section::<crate::sections::VectorConfig>();
    format!(
        "{:?}",
        (
            ctx.graph_provider.to_lowercase(),
            ctx.vector_provider.to_lowercase(),
            &ctx.graph_postgres_url,
            &ctx.vector_postgres_url,
            &ctx.relational_db_url,
            &ctx.system_root_directory,
            ctx.embedding_dimensions,
            &ctx.embedding.model,
            (
                graph.dataset_database_handler,
                vector.dataset_database_handler,
                // Not a tuning option: whether the storage may be built at
                // all (`require_collection_dimensions_apply`), and the length
                // each dataset's collections take.
                vector.collection_dimensions.raw(),
            ),
        )
    )
}

fn select_handler(
    handlers: &HandlerMap,
    kind: HandlerKind,
    name: &str,
    provider: &str,
) -> Result<Arc<dyn DatasetDatabaseHandler>, ComponentError> {
    let mut supported: Vec<&str> = handlers
        .keys()
        .filter(|(k, _)| *k == kind)
        .map(|(_, name)| name.as_str())
        .collect();
    supported.sort_unstable();
    let switch_off = "or set ENABLE_BACKEND_ACCESS_CONTROL=false to switch off per-dataset storage";
    let handler = handlers.get(&(kind, name.to_string())).ok_or_else(|| {
        ComponentError::Config(format!(
            "unsupported {kind} dataset database handler {name:?}: per-dataset storage \
                 (ENABLE_BACKEND_ACCESS_CONTROL) needs one for {kind} provider {provider:?}. \
                 Supported {kind} handlers: {supported}. Select one with \
                 {env}_DATASET_DATABASE_HANDLER, {switch_off}",
            kind = kind.label(),
            supported = supported.join(", "),
            env = kind.label().to_ascii_uppercase(),
        ))
    })?;
    if !handler.providers().contains(&provider) {
        return Err(ComponentError::Config(format!(
            "the {kind} dataset database handler {name:?} does not work with {kind} provider \
             {provider:?} (it supports {providers}), {switch_off}",
            kind = kind.label(),
            providers = handler.providers().join(", "),
        )));
    }
    Ok(Arc::clone(handler))
}

fn db_error(error: cognee_database::DatabaseError) -> ComponentError {
    ComponentError::Database(error.to_string())
}

/// A per-dataset binding failure as a graph error. A refused second open of
/// the dataset's store keeps its type (and so its `STORE_IN_USE` code).
fn graph_error(error: ComponentError) -> GraphDBError {
    match error {
        ComponentError::StoreInUse(in_use) => GraphDBError::StoreInUse(in_use),
        other => GraphDBError::ConnectionError(format!("per-dataset storage: {other}")),
    }
}

/// The vector twin of [`graph_error`].
fn vector_error(error: ComponentError) -> VectorDBError {
    match error {
        ComponentError::StoreInUse(in_use) => VectorDBError::StoreInUse(in_use),
        other => VectorDBError::StorageError(format!("per-dataset storage: {other}")),
    }
}

#[async_trait]
impl DatasetStorageLifecycle for DatasetStorage {
    async fn drop_dataset_storage(&self, dataset_id: Uuid) -> Result<bool, DatabaseError> {
        self.delete_dataset_storage(dataset_id)
            .await
            .map_err(|e| DatabaseError::QueryError(format!("per-dataset storage: {e}")))
    }

    async fn drop_all_dataset_storage(&self) -> Result<usize, DatabaseError> {
        self.prune()
            .await
            .map_err(|e| DatabaseError::QueryError(format!("per-dataset storage: {e}")))
    }
}

#[async_trait]
impl DatasetGraphResolver for DatasetStorage {
    async fn graph_for_dataset(&self, dataset_id: Uuid) -> GraphDBResult<Arc<dyn GraphDBTrait>> {
        self.graph_for(dataset_id).await.map_err(graph_error)
    }

    fn cached_graph(&self, dataset_id: Uuid) -> Option<Arc<dyn GraphDBTrait>> {
        self.cached_for(dataset_id)
            .map(|bound| Arc::clone(&bound.graph))
    }

    fn cached_graphs(&self) -> Vec<Arc<dyn GraphDBTrait>> {
        self.cached()
            .into_iter()
            .map(|bound| Arc::clone(&bound.graph))
            .collect()
    }
}

#[async_trait]
impl DatasetVectorResolver for DatasetStorage {
    async fn vector_for_dataset(&self, dataset_id: Uuid) -> VectorDBResult<Arc<dyn VectorDB>> {
        self.vector_for(dataset_id).await.map_err(vector_error)
    }

    fn cached_vector(&self, dataset_id: Uuid) -> Option<Arc<dyn VectorDB>> {
        self.cached_for(dataset_id)
            .map(|bound| Arc::clone(&bound.vector))
    }

    fn cached_vectors(&self) -> Vec<Arc<dyn VectorDB>> {
        self.cached()
            .into_iter()
            .map(|bound| Arc::clone(&bound.vector))
            .collect()
    }
}

#[cfg(all(test, feature = "sqlite", feature = "ladybug"))]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code — panics are acceptable failures"
)]
mod tests {
    use cognee_database::IngestDb;
    use cognee_models::Dataset;
    use cognee_models::dataset_scope::with_dataset;
    use serde_json::json;

    use super::*;
    use crate::ComponentRegistry;
    use crate::reembed_state::EMBEDDING_REEMBED_KEY;
    use crate::registry::tests::test_ctx;

    struct Fixture {
        _root: tempfile::TempDir,
        ctx: BackendBuildContext,
        database: Arc<dyn RelationalDb>,
        registry: ComponentRegistry,
    }

    async fn fixture(vector_provider: &str) -> Fixture {
        let root = tempfile::tempdir().unwrap();
        let mut ctx = test_ctx();
        ctx.system_root_directory = root.path().join("system");
        ctx.vector_provider = vector_provider.to_string();
        let registry = ComponentRegistry::with_builtins();
        let database = registry.build_database(&ctx).await.unwrap();
        Fixture {
            _root: root,
            ctx,
            database,
            registry,
        }
    }

    async fn dataset(fx: &Fixture, owner: Uuid) -> Uuid {
        let dataset = Dataset::new("ds".to_string(), owner, None, Uuid::new_v4());
        let id = dataset.id;
        IngestDb::create_dataset(&*fx.database, dataset)
            .await
            .unwrap();
        id
    }

    fn storage(fx: &Fixture) -> Arc<DatasetStorage> {
        fx.registry
            .build_dataset_storage(&fx.ctx, Arc::clone(&fx.database))
            .unwrap()
    }

    fn node(id: &str) -> Value {
        json!({"id": id, "name": id, "type": "Entity"})
    }

    #[tokio::test]
    async fn the_first_use_provisions_under_the_owner() {
        let fx = fixture("brute-force").await;
        let owner = Uuid::new_v4();
        let id = dataset(&fx, owner).await;
        let storage = storage(&fx);
        assert_eq!(storage.handler_names(), ("ladybug", MEMORY_HANDLER));
        assert!(
            fx.database
                .get_dataset_database(id)
                .await
                .unwrap()
                .is_none()
        );

        storage.graph_for(id).await.unwrap();
        let row = fx.database.get_dataset_database(id).await.unwrap().unwrap();
        assert_eq!(row.owner_id, Some(owner));
        assert_eq!(row.graph_database_name, format!("{id}.lbug"));
        assert_eq!(row.graph_dataset_database_handler, "ladybug");
        assert_eq!(
            row.vector_database_connection_info[EMBEDDING_DIMENSIONS_KEY],
            json!(384)
        );
        assert!(
            fx.ctx
                .system_root_directory
                .join("databases")
                .join(owner.to_string())
                .join(format!("{id}.lbug"))
                .exists(),
            "the graph file lives under the owner's databases directory"
        );
    }

    #[tokio::test]
    async fn datasets_do_not_see_each_other() {
        let fx = fixture("brute-force").await;
        let owner = Uuid::new_v4();
        let (a, b) = (dataset(&fx, owner).await, dataset(&fx, owner).await);
        let storage = storage(&fx);
        let graph = storage.graph_db();

        with_dataset(a, graph.add_node_raw(node("in-a")))
            .await
            .unwrap();
        assert!(with_dataset(a, graph.has_node("in-a")).await.unwrap());
        assert!(!with_dataset(b, graph.has_node("in-a")).await.unwrap());
        assert!(
            graph.has_node("in-a").await.is_err(),
            "unscoped access fails"
        );
    }

    #[tokio::test]
    async fn concurrent_first_uses_share_one_row_and_one_engine() {
        let fx = fixture("brute-force").await;
        let id = dataset(&fx, Uuid::new_v4()).await;
        let storage = storage(&fx);
        let (first, second) = tokio::join!(storage.graph_for(id), storage.graph_for(id));
        assert!(Arc::ptr_eq(&first.unwrap(), &second.unwrap()));
        assert_eq!(fx.database.list_dataset_databases().await.unwrap().len(), 1);

        // A second storage (another process, or a rebuilt one) reuses the row.
        // In one process an embedded graph may be open only once (a second
        // instance is refused with `StoreInUse`), so the first lets go of it.
        storage.evict(id).await;
        let other = super::tests::storage(&fx);
        other.graph_for(id).await.unwrap();
        assert_eq!(fx.database.list_dataset_databases().await.unwrap().len(), 1);
    }

    /// Per-dataset storage from two handles on one dataset (two storages
    /// over one system root and one relational database): the second
    /// storage's open of the dataset's graph and vectors is refused
    /// STORE_IN_USE, not opened next to the first, and succeeds once the
    /// first lets go.
    #[cfg(all(feature = "lancedb", not(target_os = "android")))]
    #[tokio::test]
    async fn a_second_storage_on_one_dataset_is_refused() {
        let fx = fixture("lancedb").await;
        let id = dataset(&fx, Uuid::new_v4()).await;
        let first = storage(&fx);
        let second = storage(&fx);
        assert!(!Arc::ptr_eq(&first, &second), "two storages");
        first.graph_for(id).await.unwrap();
        with_dataset(id, first.vector_db().list_collections())
            .await
            .unwrap();

        match second.graph_for(id).await {
            Err(ComponentError::StoreInUse(in_use)) => {
                assert_eq!(in_use.store(), "ladybug graph");
                assert_eq!(
                    in_use.reason(),
                    cognee_utils::InUseReason::OpenInThisProcess
                );
            }
            Err(e) => panic!("expected STORE_IN_USE, got {e}"),
            Ok(_) => panic!("the dataset's graph is open in the first storage"),
        }
        let error = with_dataset(id, second.vector_db().list_collections())
            .await
            .expect_err("the dataset's vectors are open in the first storage");
        assert!(matches!(error, VectorDBError::StoreInUse(_)), "{error}");

        first.evict(id).await;
        second
            .graph_for(id)
            .await
            .expect("free once the first let go");
    }

    /// The shared stores' own locations are not part of the storage: a
    /// change of `graph_file_path` / `vector_db_url` (which no per-dataset
    /// store derives from) keeps it, so its open dataset engines are not
    /// opened a second time by a new storage; the system root, which they
    /// do derive from, does not.
    #[tokio::test]
    async fn only_what_the_handlers_read_identifies_the_storage() {
        let fx = fixture("brute-force").await;
        let built = storage(&fx);
        let mut ctx = fx.ctx.clone();
        ctx.graph_file_path = "/elsewhere/graph".to_string();
        ctx.vector_db_url = "/elsewhere/vectors.lance".to_string();
        assert!(
            built.serves(&ctx),
            "the shared store paths keep the storage"
        );
        ctx.system_root_directory = ctx.system_root_directory.join("moved");
        assert!(!built.serves(&ctx), "the system root moves every dataset");
    }

    #[test]
    fn a_refused_second_open_keeps_its_type_through_the_routing_errors() {
        let dir = tempfile::tempdir().unwrap();
        // A child of the tempdir: the lock file, its sibling, goes with it.
        let store = dir.path().join("store");
        let _held = cognee_utils::StoreClaim::acquire(&store, "test").unwrap();
        let in_use = || {
            ComponentError::StoreInUse(
                cognee_utils::StoreClaim::acquire(&store, "test").unwrap_err(),
            )
        };
        assert!(matches!(graph_error(in_use()), GraphDBError::StoreInUse(_)));
        assert!(matches!(
            vector_error(in_use()),
            VectorDBError::StoreInUse(_)
        ));
        assert!(matches!(
            graph_error(ComponentError::Config("x".into())),
            GraphDBError::ConnectionError(_)
        ));
    }

    #[tokio::test]
    async fn an_unknown_dataset_is_not_provisioned() {
        let fx = fixture("brute-force").await;
        let error = storage(&fx).graph_for(Uuid::new_v4()).await.err().unwrap();
        assert!(error.to_string().contains("does not exist"), "{error}");
        assert!(
            fx.database
                .list_dataset_databases()
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn another_embedding_width_is_refused() {
        let mut fx = fixture("brute-force").await;
        let id = dataset(&fx, Uuid::new_v4()).await;
        storage(&fx).vector_for(id).await.unwrap();

        fx.ctx.embedding_dimensions = 1536;
        fx.ctx.embedding.model = "text-embedding-3-small".to_string();
        let error = storage(&fx).vector_for(id).await.err().unwrap();
        let message = error.to_string();
        assert!(message.contains("384 dimensions"), "{message}");
        assert!(message.contains("text-embedding-3-small"), "{message}");
    }

    /// A row recording an unfinished re-embed refuses every bind, whatever
    /// the configured model (Python's `DatasetReembedIncompleteError`).
    #[tokio::test]
    async fn an_unfinished_reembed_refuses_every_bind() {
        let fx = fixture("brute-force").await;
        let id = dataset(&fx, Uuid::new_v4()).await;
        let storage = storage(&fx);
        storage.vector_for(id).await.unwrap();

        let mut session = storage.begin_reembed(id).await.unwrap().unwrap();
        assert_eq!(session.vector_info()[EMBEDDING_DIMENSIONS_KEY], json!(384));
        let mut progress = Map::new();
        progress.insert(
            EMBEDDING_REEMBED_KEY.to_string(),
            json!({EMBEDDING_MODEL_KEY: "next-model", EMBEDDING_DIMENSIONS_KEY: 384}),
        );
        storage
            .record_reembed(&mut session, progress, &[])
            .await
            .unwrap();
        storage.release_reembed_gate(&mut session);

        // The cached engines were taken: the next bind reads the row.
        for error in [
            storage.vector_for(id).await.err().unwrap(),
            storage.graph_for(id).await.err().unwrap(),
        ] {
            match error {
                ComponentError::DatasetReembedIncomplete(refusal) => {
                    assert_eq!(refusal.dataset_id, id);
                    assert_eq!(refusal.target_model, "next-model");
                }
                other => panic!("expected DatasetReembedIncomplete, got {other:?}"),
            }
        }
        // Through the routing engine it is a message that still carries it.
        let routed = with_dataset(id, async {
            storage.vector_db().collection_size("A", "b").await
        })
        .await
        .err()
        .unwrap();
        assert!(
            DatasetReembedIncomplete::find_in(&routed.to_string()).is_some(),
            "{routed}"
        );
        // Ending an unfinished session leaves the dataset refused.
        storage.end_reembed(session).await;
        assert!(storage.vector_for(id).await.is_err());

        let mut session = storage.begin_reembed(id).await.unwrap().unwrap();
        storage
            .record_reembed(&mut session, Map::new(), &[EMBEDDING_REEMBED_KEY])
            .await
            .unwrap();
        storage.end_reembed(session).await;
        storage.vector_for(id).await.unwrap();
    }

    /// The session's engines are the cached ones, and go back into the cache
    /// when the re-embed finished: an in-memory store keeps its rows.
    #[tokio::test]
    async fn a_finished_reembed_hands_its_engines_back() {
        let fx = fixture("brute-force").await;
        let id = dataset(&fx, Uuid::new_v4()).await;
        let storage = storage(&fx);
        let vector = storage.vector_for(id).await.unwrap();
        vector.create_collection("A", "b", 2).await.unwrap();

        assert!(
            storage
                .begin_reembed(Uuid::new_v4())
                .await
                .unwrap()
                .is_none()
        );
        let session = storage.begin_reembed(id).await.unwrap().unwrap();
        assert!(session.vector_db().has_collection("A", "b").await.unwrap());
        assert_eq!(storage.open_dataset_count(), 0);
        storage.end_reembed(session).await;
        assert_eq!(storage.open_dataset_count(), 1);
        let again = storage.vector_for(id).await.unwrap();
        assert!(again.has_collection("A", "b").await.unwrap());
    }

    #[tokio::test]
    async fn collection_dimensions_are_refused_before_any_dataset_store() {
        let mut fx = fixture("brute-force").await;
        let built = storage(&fx);
        fx.ctx.sections.insert(
            "vector.collection_dimensions".to_string(),
            json!({"Entity_name": 8}),
        );
        assert!(
            !built.serves(&fx.ctx),
            "the setting is part of the storage fingerprint"
        );
        let message = fx
            .registry
            .build_dataset_storage(&fx.ctx, Arc::clone(&fx.database))
            .err()
            .unwrap()
            .to_string();
        assert!(
            message.contains("the 'brute-force' vector store does not support"),
            "{message}"
        );
        assert!(
            message.contains("[CollectionVectorLengthSettingError]"),
            "{message}"
        );

        fx.ctx
            .sections
            .insert("vector.collection_dimensions".to_string(), json!("{oops"));
        let message = fx
            .registry
            .build_dataset_storage(&fx.ctx, Arc::clone(&fx.database))
            .err()
            .unwrap()
            .to_string();
        assert!(message.contains("must be a JSON object"), "{message}");
    }

    #[cfg(all(feature = "lancedb", not(target_os = "android")))]
    #[tokio::test]
    async fn lancedb_dataset_storage_takes_collection_dimensions() {
        use cognee_vector::{LanceDbAdapter, VectorPoint};

        let mut fx = fixture("lancedb").await;
        fx.ctx.sections.insert(
            "vector.collection_dimensions".to_string(),
            json!({"Entity_name": 8}),
        );
        let owner = Uuid::new_v4();
        let id = dataset(&fx, owner).await;
        let storage = storage(&fx);
        let vectors = storage.vector_db();

        // A model-length vector written to the named collection through the
        // dataset's routed store is stored cut to 8 numbers.
        let mut model = vec![0.0f32; 384];
        model[0] = 1.0;
        with_dataset(
            id,
            vectors.upsert_raw_vectors(
                "Entity",
                "name",
                &[VectorPoint::new(Uuid::new_v4(), model.clone())],
            ),
        )
        .await
        .unwrap();
        let hits = with_dataset(id, vectors.search_similar("Entity", "name", &model, 1))
            .await
            .unwrap();
        assert_eq!(hits.len(), 1, "a model-length query is cut the same way");

        // The dataset's own LanceDB file, opened without the setting, holds
        // 8-number vectors. Its engine is let go of first: a second live open
        // of the directory is refused.
        drop((vectors, storage));
        let plain = LanceDbAdapter::new(
            fx.ctx
                .system_root_directory
                .join("databases")
                .join(owner.to_string())
                .join(format!("{id}.lance.db")),
        )
        .await
        .unwrap();
        let mut short = vec![0.0f32; 8];
        short[0] = 1.0;
        assert_eq!(
            plain
                .search_similar("Entity", "name", &short, 1)
                .await
                .unwrap()
                .len(),
            1
        );
        match plain.search_similar("Entity", "name", &model, 1).await {
            Err(VectorDBError::DimensionMismatch {
                expected: 8,
                actual: 384,
                ..
            }) => {}
            other => panic!("the stored collection holds 8 numbers, got {other:?}"),
        }

        fx.ctx.sections.insert(
            "vector.collection_dimensions".to_string(),
            json!({"Entity_name": 385}),
        );
        let message = fx
            .registry
            .build_dataset_storage(&fx.ctx, Arc::clone(&fx.database))
            .err()
            .unwrap()
            .to_string();
        assert!(
            message.contains("longer than the embedding model's 384"),
            "{message}"
        );
    }

    #[tokio::test]
    async fn a_handler_for_another_provider_is_refused() {
        let mut fx = fixture("brute-force").await;
        fx.ctx.sections.insert(
            "vector.dataset_database_handler".to_string(),
            json!("lancedb"),
        );
        let error = fx
            .registry
            .build_dataset_storage(&fx.ctx, Arc::clone(&fx.database))
            .err()
            .unwrap();
        let message = error.to_string();
        assert!(
            message.contains("does not work with vector provider"),
            "{message}"
        );
        assert!(
            message.contains("ENABLE_BACKEND_ACCESS_CONTROL=false"),
            "{message}"
        );

        fx.ctx
            .sections
            .insert("vector.dataset_database_handler".to_string(), json!("nope"));
        let message = fx
            .registry
            .build_dataset_storage(&fx.ctx, Arc::clone(&fx.database))
            .err()
            .unwrap()
            .to_string();
        assert!(
            message.contains("unsupported vector dataset database handler"),
            "{message}"
        );
        assert!(message.contains("memory"), "{message}");
    }

    /// A first use racing a delete never caches an engine on the dropped
    /// databases: it waits for the delete and binds the dataset afresh.
    #[tokio::test]
    async fn a_bind_racing_a_delete_binds_afresh() {
        let fx = fixture("brute-force").await;
        let id = dataset(&fx, Uuid::new_v4()).await;
        let storage = storage(&fx);
        let before = storage.graph_for(id).await.unwrap();

        // As `delete_dataset_storage` does: the gate, then the eviction; a bind
        // arriving now finds nothing cached and must wait for the drop.
        let gate = storage.gate(id);
        let deleting = gate.write().await;
        storage.evict(id).await;
        let racing = {
            let storage = Arc::clone(&storage);
            tokio::spawn(async move { storage.graph_for(id).await })
        };
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(!racing.is_finished(), "the bind waits for the delete");
        fx.database.delete_dataset_database(id).await.unwrap();
        drop(deleting);

        let after = racing.await.unwrap().unwrap();
        assert!(
            !Arc::ptr_eq(&before, &after),
            "a fresh engine, not the evicted one"
        );
        assert_eq!(fx.database.list_dataset_databases().await.unwrap().len(), 1);
    }

    /// A look at a dataset without storage provisions nothing; once it is
    /// provisioned the look binds the same cached engines; after a delete it
    /// finds nothing again.
    #[tokio::test]
    async fn existing_engines_are_looked_up_without_provisioning() {
        let fx = fixture("brute-force").await;
        let owner = Uuid::new_v4();
        let id = dataset(&fx, owner).await;
        let storage = storage(&fx);
        let owner_dir = fx
            .ctx
            .system_root_directory
            .join("databases")
            .join(owner.to_string());

        assert!(storage.existing_graph_for(id).await.unwrap().is_none());
        assert!(storage.existing_vector_for(id).await.unwrap().is_none());
        assert!(
            fx.database
                .list_dataset_databases()
                .await
                .unwrap()
                .is_empty(),
            "a look inserts no row"
        );
        assert!(!owner_dir.exists(), "a look creates no directory");
        assert_eq!(storage.open_dataset_count(), 0, "a look caches nothing");
        assert!(
            storage
                .existing_graph_for(Uuid::new_v4())
                .await
                .unwrap()
                .is_none(),
            "an unknown dataset is simply absent"
        );

        let provisioned = storage.graph_for(id).await.unwrap();
        let looked = storage.existing_graph_for(id).await.unwrap().unwrap();
        assert!(Arc::ptr_eq(&provisioned, &looked), "the cached engine");
        assert!(storage.existing_vector_for(id).await.unwrap().is_some());
        assert_eq!(storage.open_dataset_count(), 1);

        // Another storage (another process) binds from the row it finds. In
        // one process an embedded graph may be open only once (a second
        // instance is refused with `StoreInUse`), so each lets go in turn.
        storage.evict(id).await;
        let other = super::tests::storage(&fx);
        assert!(other.existing_graph_for(id).await.unwrap().is_some());
        assert_eq!(other.open_dataset_count(), 1);
        assert_eq!(fx.database.list_dataset_databases().await.unwrap().len(), 1);
        other.evict(id).await;

        assert!(storage.delete_dataset_storage(id).await.unwrap());
        assert_eq!(storage.open_dataset_count(), 0);
        assert!(storage.existing_graph_for(id).await.unwrap().is_none());
        assert!(
            fx.database
                .get_dataset_database(id)
                .await
                .unwrap()
                .is_none()
        );
        assert!(!owner_dir.join(format!("{id}.lbug")).exists());
    }

    /// A look honours the embedding-width check a bind makes.
    #[tokio::test]
    async fn a_look_refuses_another_embedding_width() {
        let mut fx = fixture("brute-force").await;
        let id = dataset(&fx, Uuid::new_v4()).await;
        storage(&fx).vector_for(id).await.unwrap();
        fx.ctx.embedding_dimensions = 1536;
        let error = storage(&fx).existing_vector_for(id).await.err().unwrap();
        assert!(error.to_string().contains("384 dimensions"), "{error}");
    }

    #[tokio::test]
    async fn the_probe_reports_the_embedded_directory_and_memory() {
        let fx = fixture("brute-force").await;
        let probe = storage(&fx).probe().await;
        assert!(probe.is_ok(), "{probe:?}");
        let databases = fx.ctx.system_root_directory.join("databases");
        assert!(
            probe
                .graph
                .as_ref()
                .unwrap()
                .contains(&databases.display().to_string()),
            "{probe:?}"
        );
        assert_eq!(probe.vector.unwrap(), "in-memory");
        assert!(databases.is_dir());
        assert_eq!(
            std::fs::read_dir(&databases).unwrap().count(),
            0,
            "the probe writes nothing"
        );
    }

    #[tokio::test]
    async fn the_probe_fails_when_the_databases_directory_is_a_file() {
        let fx = fixture("brute-force").await;
        std::fs::create_dir_all(&fx.ctx.system_root_directory).unwrap();
        std::fs::write(fx.ctx.system_root_directory.join("databases"), b"").unwrap();
        let probe = storage(&fx).probe().await;
        let error = probe.graph.err().unwrap().to_string();
        assert!(error.contains("databases"), "{error}");
        assert!(probe.vector.is_ok(), "the memory handler is unaffected");
    }

    #[cfg(feature = "lancedb")]
    #[tokio::test]
    async fn delete_and_prune_drop_the_files_and_rows() {
        let fx = fixture("lancedb").await;
        let owner = Uuid::new_v4();
        let (a, b) = (dataset(&fx, owner).await, dataset(&fx, owner).await);
        let storage = storage(&fx);
        assert_eq!(storage.handler_names(), ("ladybug", "lancedb"));
        let vectors = storage.vector_db();
        for id in [a, b] {
            with_dataset(id, vectors.create_collection("Entity", "name", 384))
                .await
                .unwrap();
            storage.graph_for(id).await.unwrap();
        }
        let owner_dir = fx
            .ctx
            .system_root_directory
            .join("databases")
            .join(owner.to_string());
        assert!(owner_dir.join(format!("{a}.lance.db")).exists());
        assert!(owner_dir.join(format!("{a}.lbug")).exists());

        assert!(storage.delete_dataset_storage(a).await.unwrap());
        assert!(!owner_dir.join(format!("{a}.lance.db")).exists());
        assert!(!owner_dir.join(format!("{a}.lbug")).exists());
        assert!(fx.database.get_dataset_database(a).await.unwrap().is_none());
        assert!(owner_dir.join(format!("{b}.lbug")).exists());
        assert!(!storage.delete_dataset_storage(a).await.unwrap());

        // A deleted dataset's next use starts empty.
        assert!(
            !with_dataset(a, vectors.has_collection("Entity", "name"))
                .await
                .unwrap()
        );

        assert_eq!(storage.prune().await.unwrap(), 2);
        assert!(!owner_dir.join(format!("{b}.lbug")).exists());
        assert!(
            fx.database
                .list_dataset_databases()
                .await
                .unwrap()
                .is_empty()
        );
    }
}
