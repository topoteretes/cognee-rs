//! Unified public API for Cognee-Rust.
//!
//! This crate provides a single entry point by re-exporting the core operations:
//! - add (`AddPipeline`)
//! - cognify (`cognify()` free function and related types)
//! - search (`SearchBuilder`/`SearchOrchestrator` and related types)
//!
//! ## OpenTelemetry support
//!
//! Cognee emits structured spans for every pipeline stage, search retriever,
//! and HTTP route. To export them to an OTLP collector (Grafana Tempo,
//! Honeycomb, Dash0, in-cluster `otel-collector`, ...), enable the
//! `telemetry` cargo feature and set `OTEL_EXPORTER_OTLP_ENDPOINT`:
//!
//! ```ignore
//! use cognee::telemetry::{init_telemetry, TelemetryGuard};
//! use cognee::config::{ConfigManager, Settings};
//! use tracing_subscriber::Registry;
//!
//! let settings: Settings = ConfigManager::from_env().settings().clone();
//! let (_layer, _guard) = init_telemetry::<Registry>(&settings)
//!     .expect("telemetry init");
//! // ... compose `_layer` onto your subscriber; spans are flushed when
//! // `_guard` is dropped.
//! ```
//!
//! See [`docs/observability/opentelemetry.md`](https://github.com/topoteretes/cognee-rs/blob/main/docs/observability/opentelemetry.md)
//! for the full operator guide, env-var reference, and deployment recipes.

/// Core pipeline orchestration primitives.
pub mod core {
    pub use cognee_core::*;
}

/// Data ingestion (add) pipeline.
pub mod add {
    /// Code-project detection and the repo manifest (`add(<directory>)`).
    pub use cognee_ingestion::code_repo;
    /// Remote repositories: clone URLs, branches, credentials, redaction
    /// and the `ALLOW_HTTP_REQUESTS` gate (`add(<repository URL>)`,
    /// `remember(content_type="code")`).
    pub use cognee_ingestion::resolve_repo;
    pub use cognee_ingestion::{
        AddParams, AddPipeline, ContentHasher, HashAlgorithm, IngestionError, InvalidDatasetName,
        LoaderRegistry, ProcessedInput, build_add_pipeline, build_add_pipeline_with_acl,
        check_dataset_name, generate_dataset_id, generate_unique_data_id, make_persist_data_task,
        make_persist_data_task_with_acl, make_process_input_task,
        make_process_input_task_with_loaders, persist_data, persist_data_with_acl,
        persist_data_with_acl_and_locks, process_input, process_input_with_loaders,
    };
}

/// Knowledge-graph extraction (cognify) pipeline.
pub mod cognify {
    #[cfg(feature = "hf-tokenizer")]
    pub use cognee_chunking::HuggingFaceTokenCounter;
    #[cfg(feature = "tiktoken")]
    pub use cognee_chunking::TikTokenCounter;
    pub use cognee_chunking::{
        ChunkingError, CutType, TokenCountMode, TokenCounter, TokenCounterKind, WordCounter,
    };
    pub use cognee_cognify::*;
}

/// Search pipeline and retrieval strategies.
pub mod search {
    pub use cognee_search::*;
}

/// Data and dataset deletion pipeline.
pub mod delete {
    pub use cognee_delete::*;
}

/// Core data models.
pub mod models {
    pub use cognee_models::*;
}

/// File storage abstraction.
pub mod storage {
    pub use cognee_storage::*;
}

/// Metadata database abstraction.
pub mod database {
    pub use cognee_database::*;
}

/// Graph database abstraction.
pub mod graph {
    #[cfg(feature = "ladybug")]
    pub use cognee_graph::LadybugAdapter;
    #[cfg(any(test, feature = "testing"))]
    pub use cognee_graph::MockGraphDB;
    pub use cognee_graph::{
        EdgeData, GraphDBError, GraphDBResult, GraphDBTrait, GraphDBTraitExt, GraphEdge, GraphNode,
        NodeData,
    };
}

/// Vector database abstraction.
///
/// `BruteForceVectorDB` — pure-Rust in-memory edge/Android backend.
pub mod vector {
    pub use cognee_vector::BruteForceVectorDB;
    #[cfg(feature = "testing")]
    pub use cognee_vector::MockVectorDB;
    #[cfg(feature = "pgvector")]
    pub use cognee_vector::PgVectorAdapter;
    pub use cognee_vector::{
        CollectionConfig, DistanceMetric, SearchResult, VectorDB, VectorDBError, VectorDBResult,
        VectorPoint,
    };
}

/// Embedding engine abstraction and providers.
pub mod embedding {
    pub use cognee_embedding::utils::{
        handle_embedding_response, is_embeddable, sanitize_embedding_inputs,
    };
    pub use cognee_embedding::{
        EmbeddingConfig, EmbeddingEngine, EmbeddingError, EmbeddingProvider, EmbeddingResult,
        MockEmbeddingEngine, OllamaEmbeddingEngine, OpenAICompatibleEmbeddingEngine,
    };
    #[cfg(feature = "onnx")]
    pub use cognee_embedding::{
        ModelUrls, OnnxEmbeddingConfig, OnnxEmbeddingEngine, download_model, ensure_model_exists,
        ensure_tokenizer_exists,
    };
}

/// LLM provider abstraction.
pub mod llm {
    pub use cognee_llm::*;
}

/// Ontology resolution.
pub mod ontology {
    pub use cognee_ontology::*;
}

/// COGX export — portable archives importable by the Python SDK.
pub mod migration {
    pub use cognee_migration::*;
}

/// Knowledge-graph visualization (requires `visualization` feature).
#[cfg(feature = "visualization")]
pub mod visualization {
    pub use cognee_visualization::*;
}

#[cfg(feature = "visualization")]
pub use cognee_visualization::{VisualizationError, visualize};

/// Session management.
pub mod session;

/// Top-level API functions mirroring the Python SDK.
pub mod api;
/// Detached tasks (the automatic improve) and the drain that awaits them.
pub mod background_tasks;
/// Component lifecycle management.
pub mod component_manager;
/// Runtime configuration management.
pub mod config;
/// Pipeline execution context.
pub mod context;
/// Component error types.
pub mod error;

/// Product-analytics telemetry.
pub mod telemetry;

pub use api::{DatasetDb, DatasetError, DatasetManager};
pub use background_tasks::{
    BackgroundTasks, pending_background_tasks, spawn_background_task, wait_for_background_tasks,
};
pub use component_manager::{ComponentManager, GraphExtractorChoice};
pub use config::{ConfigError, ConfigManager, Settings};
pub use context::PipelineContext;
pub use error::ComponentError;
// Adapter-registry surface — so external entry points can build and
// register factories via `cognee::` paths without a direct dependency edge
// beyond where they define the impls.
pub use cognee_components::{
    AUTO_GRAPH_EXTRACTOR, BackendBuildContext, ComponentRegistry, DefaultEmbeddingFactory,
    EmbeddingConfig, EmbeddingFactory, EmbeddingInputs, GLINER_GRAPH_EXTRACTOR, GraphDbFactory,
    GraphExtractorFactory, LLM_GRAPH_EXTRACTOR, LlmConfig, LlmFactory, LlmInputs,
    OntologyResolverFactory, StorageFactory, VectorDbFactory, is_auto_graph_extractor,
    keyless_extractor_unavailable, ontology_file_paths,
};

/// Convenience re-exports for common usage.
pub mod prelude {
    pub use crate::add::AddPipeline;
    pub use crate::api::DatasetManager;
    pub use crate::api::{
        ApiError, DatasetRef, ForgetResult, ForgetTarget, ImproveParams, ImproveResult,
        PruneResult, PruneTarget, RecallItem, RecallResult, RecallSource, RememberItemInfo,
        RememberResult, RememberStatus, UpdateResult, forget, improve, prune_data, prune_system,
        recall, remember, update,
    };
    pub use crate::cognify::{CognifyConfig, cognify};
    pub use crate::core::{
        AsyncRuntime, CancellationHandle, CancellationToken, CpuPool, CpuPoolExt, ExecutionError,
        NoopWatcher, Pipeline, PipelineWatcher, ProgressToken, RayonThreadPool, RetryDelay,
        RetryPolicy, Task, TaskContext, TaskContextBuilder, TaskInfo, Value, execute,
        execute_blocking, execute_in_background,
    };
    pub use crate::database::{AclDb, DeleteDb, IngestDb, RelationalDb, SearchHistoryDb};
    pub use crate::graph::GraphDBTrait;
    pub use crate::llm::Llm;
    pub use crate::models::{Data, DataInput, Dataset};
    pub use crate::search::{SearchBuilder, SearchOrchestrator, SearchRequest, SearchType};
    pub use crate::storage::{LocalStorage, StorageTrait};
    pub use crate::vector::VectorDB;
    pub use uuid::Uuid;
}

pub use add::{
    AddParams, AddPipeline, ContentHasher, ProcessedInput, build_add_pipeline, generate_dataset_id,
    make_persist_data_task, make_process_input_task, persist_data, process_input,
};

/// Re-exported for the CODE search's consumers outside this crate (the CLI's
/// result printer and diagram writer): the operation list and the
/// Python-compatible JSON forms.
pub use cognee_code_graph;
pub use cognee_core;
pub use cognee_database;
pub use cognee_delete;
pub use cognee_embedding;
pub use cognee_graph;
pub use cognee_llm;
pub use cognee_models;
pub use cognee_ontology;
pub use cognee_session;
pub use cognee_storage;
/// Re-exported so teardown paths outside this crate (the CLI, the bindings'
/// handle) can call [`cognee_telemetry::flush`] without taking their own
/// dependency on the telemetry crate. `send_telemetry` is fire-and-forget, so an
/// explicit teardown has to flush or the last event is dropped on the floor.
pub use cognee_telemetry;
pub use cognee_vector;
pub use uuid;
