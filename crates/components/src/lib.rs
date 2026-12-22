//! `cognee-components` — shared construction of pipeline backends.
//!
//! Both the `ComponentManager` (cognee, lazy version-cached) and the HTTP
//! server's standalone wiring (eager) build the same seven backends — storage,
//! relational database, graph DB, vector DB, embedding engine, LLM, and
//! transcriber. This crate holds that construction logic once, behind a
//! [`ComponentRegistry`] that maps provider ids to adapter factories.
//!
//! ## Extension
//!
//! External adapter crates implement [`VectorDbFactory`] / [`GraphDbFactory`]
//! / [`LlmFactory`] / [`EmbeddingFactory`] / [`RelationalDbFactory`] / [`SessionStoreFactory`] /
//! [`StorageFactory`] /
//! [`OntologyResolverFactory`] / [`GraphExtractorFactory`] and register them
//! via explicit dependency injection:
//!
//! ```ignore
//! let mut reg = ComponentRegistry::with_builtins();
//! reg.register_vector(Arc::new(QdrantVectorFactory));
//! reg.register_llm(Arc::new(LiteRtLlmFactory));
//! // hand `reg` to ComponentManager::with_registry / wire_default_backends_with
//! ```
//!
//! ## The construction contract
//!
//! Callers lower their own config type into a [`BackendBuildContext`], doing all
//! provider-specific URL resolution and environment reads at that boundary. The
//! registry and its factories are pure over the context — see
//! [`context`] for details.

mod builtins;
mod context;
pub mod dataset_storage;
mod error;
#[cfg(any(feature = "pgvector", feature = "pggraph"))]
mod pg_admin;
/// Re-exported from `cognee_database`, where the `add` path reads it too.
pub use cognee_database::reembed_state;
mod registry;
pub mod sections;
mod traits;

pub use builtins::dataset_handlers::{
    LadybugDatasetHandler, LanceDbDatasetHandler, MemoryDatasetHandler,
};
pub use builtins::embedding::{OnnxAssetDefaults, onnx_asset_defaults};
#[cfg(feature = "ladybug")]
pub use builtins::graph::ladybug_graph_path;
#[cfg(any(feature = "pgvector", feature = "pggraph"))]
pub use builtins::pg_dataset_handlers::PostgresDatasetHandler;
#[cfg(feature = "lancedb")]
pub use builtins::vector::lancedb_path;
pub use builtins::{build_database, build_embedding_config, build_storage};
pub use cognee_code_graph::CodeGraphConfig;
pub use context::{
    AwsInputs, BackendBuildContext, EmbeddingInputs, LlmInputs, parse_reasoning_override,
    parse_structured_output_mode,
};
pub use dataset_storage::{
    DatasetDatabaseHandler, DatasetStorage, EMBEDDING_DIMENSIONS_KEY, EMBEDDING_MODEL_KEY,
    HandlerKind, HandlerRecord, ReembedSession, StorageProbe, default_graph_handler,
    default_vector_handler,
};
pub use error::ComponentError;
pub use reembed_state::{DatasetReembedIncomplete, EMBEDDING_REEMBED_KEY, STAGED_COLLECTIONS_KEY};
pub use registry::{
    AUTO_GRAPH_EXTRACTOR, ComponentRegistry, GLINER_GRAPH_EXTRACTOR, LLM_GRAPH_EXTRACTOR,
    default_graph_provider, embedded_store_inputs, graph_store_inputs, is_auto_graph_extractor,
    keyless_extractor_unavailable, own_section_values, resolve_graph_extractor_kind,
    store_location, vector_store_inputs,
};
pub use sections::{
    AnthropicConfig, AwsConfig, CognifySettings, CollectionDimensionsSetting, EmbeddingConfig,
    FsSessionConfig, GraphConfig, GraphExtractionConfig, HybridSearchSettings, ImproveSettings,
    LOCAL_EMBEDDING, LlmConfig, OllamaEmbeddingConfig, OnnxEmbeddingConfig, OntologyConfig,
    OpenAiCompatibleConfig, OpenAiCompatibleEmbeddingConfig, RecallSettings, RedisSessionConfig,
    RelationalConfig, SearchSettings, SessionConfig, StorageConfig, VectorConfig,
};
pub use traits::{
    EmbeddingFactory, GraphDbFactory, GraphExtractorFactory, LlmFactory, OntologyResolverFactory,
    RelationalDbFactory, SessionStoreFactory, StorageFactory, VectorDbFactory,
};

// Re-export the default embedding factory so external callers can compose it.
pub use builtins::database::SeaOrmRelationalFactory;
pub use builtins::embedding::DefaultEmbeddingFactory;
pub use builtins::ontology::{RdfLibOntologyFactory, ontology_file_paths};
pub use builtins::session::RelationalSessionFactory;
pub use builtins::storage::LocalStorageFactory;

/// Compile-time assertion that the registry is `Send + Sync`, so a
/// `ComponentManager` holding one stays `Send + Sync` (required by the
/// `Arc<HandleState>` bindings layer).
const _: fn() = || {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<ComponentRegistry>();
};
