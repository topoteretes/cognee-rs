//! Knowledge-graph extraction pipeline (classify → chunk → extract → summarize → index).

/// One bounded stream of per-chunk LLM calls, with a fail-fast stop.
mod chunk_dispatch;
pub mod code_cluster;
/// Configuration module for the cognify pipeline.
pub mod config;
/// Dataset resolver module.
pub mod dataset_resolver;
/// Per-document assembly and one ordered writer (SDK-1694 O4b).
mod document_stage;
/// Runtime custom graph schemas and DataPoints.
pub mod dynamic_graph;
/// Early chunk indexing: chunks searchable before extraction (SDK-1694 F2).
pub mod early_indexing;
/// Capture of the graph-edge evidence sidecar (`provenance_edge_evidence`).
pub mod edge_evidence;
/// Whole-graph repair for `EdgeType` vector rows a killed run never wrote.
pub mod edge_reindex;
/// Error types module.
pub mod error;
/// Fact extraction module.
pub mod fact_extraction;
/// Failure-handling vocabulary (the two axes, the failure report).
pub mod failure;
/// The global context index (bucket and root summaries above a dataset).
pub mod global_context_index;
/// LLM-free graph extraction backends.
pub mod graph_backend;
/// Graph extraction module.
pub mod graph_extraction;
/// Graph integration module.
pub mod graph_integration;
/// The JSON graph-model spec DSL, compiled into a graph schema.
pub mod graph_spec;
/// Improve-stage building blocks (the name is historical, SDK-1039 D3).
pub mod memify;
/// Pipeline orchestration module.
mod persist;
pub mod pipeline;
/// Run-orchestration policy: what a finished run sweeps, marks and records.
pub mod rollback;
/// Cognify routing policy: which task route a data item takes.
pub mod routing;
/// The properties a cognify node is stored with (SDK-1828 N2, N5).
mod stored_node;
/// Summarization module.
pub mod summarization;
/// Pipeline tasks module.
pub mod tasks;
/// Deterministic date hints for the default graph prompt.
pub mod temporal_hints;

pub use config::{
    ChunkAttachment, ChunkStrategy, CognifyConfig, ConfigError, CustomChunker, ExtractionStrategy,
    GraphBackendHandle, OntologyMode, parse_graph_schema,
};
pub use dataset_resolver::{DatasetRef, DatasetResolver, cognify_dataset_refs, cognify_datasets};
pub use dynamic_graph::{
    DynamicDataPoint, DynamicGraph, DynamicGraphError, DynamicGraphSchema, DynamicModelSchema,
    DynamicRelationship, DynamicTypedEdge, EDGE_KEYWORD, FROM_IDENTITY_KEYWORD, StoredDynamicGraph,
};
pub use edge_reindex::{EdgeReindexOptions, EdgeReindexReport, reindex_edge_types};
pub use error::CognifyError;
pub use fact_extraction::{Edge, FactExtractor, GraphModel, KnowledgeGraph, Node};
pub use failure::{
    FailurePolicy, FailureReport, FailureStage, FailureStop, RollbackScope, StageFailure,
};
pub use global_context_index::{
    GlobalContextIndexMethod, IndexStore, LlmIndexOptions, build_global_context_index,
};
pub use graph_backend::{
    ChunkExtractionError, ChunkGraphExtractor, ChunkGraphResult, ChunkRef, ExtractionContext,
    GraphBackendError, MockChunkGraphExtractor,
};
pub use graph_extraction::{GraphExtractable, Relationship, get_graph_from_model};
pub use graph_integration::{
    DeduplicationResult, EdgeResolutionStats, EndpointScope, Expansion, GraphEdgePair,
    GraphNodePair, TimestampNode, deduplicate_nodes_and_edges, expand_extracted_graphs,
    expand_extracted_graphs_by_unit, expand_with_nodes_and_edges,
    expand_with_nodes_and_edges_with_stats, extraction_units, merge_expansions,
};
pub use graph_spec::{
    Cardinality, EntitySpec, EnumFieldSpec, FieldSpec, GraphSchemaOptions, GraphSchemaSpec,
    GraphSpecError, InverseSpec, MAX_ENTITIES, MAX_FIELDS_PER_ENTITY, PrimitiveFieldSpec,
    PrimitiveType, RelationFieldSpec, RelationSpec, graph_model_from_spec,
    graph_schema_from_spec_value, graph_spec_to_json_schema,
};
pub use memify::{
    CuratorBatchOutput, DistillError, DistillSessionsResult, DistillationResult,
    DistillationStatus, FeedbackApplyResult, FeedbackError, NODE_EMBED_BATCH_SIZE,
    PersistSessionsError, PersistSessionsResult, ProposedLesson, REASON_BACKEND_UNSUPPORTED,
    RejectionReason, TruthBuildStatus, TruthSubspaceResult, WrittenLesson,
    apply_feedback_weights_pipeline, build_truth_subspace, distill_session,
    distill_sessions_in_knowledge_graph, persist_sessions_in_knowledge_graph,
    render_lesson_document,
};
pub use routing::{CognifyRoute, CognifyRouteError, cognify_route_for};

/// Re-export of the truth-subspace default slot capacity so callers (e.g.
/// `crates/lib`'s `improve()` Stage 2d) can pass it without depending on
/// `cognee-truth-subspace` directly.
pub use cognee_truth_subspace::DEFAULT_K;
pub use pipeline::{CognifyResult, IndexedFieldsStats, ItemOutcome, ItemStatus};
pub use summarization::{SummarizeOutcome, SummarizedContent, SummaryExtractor, TextSummary};
pub use tasks::{
    AttributedDynamicGraph, CODE_GRAPH_PIPELINE_NAME, COGNIFY_DOCUMENTS_TASK_NAME,
    ClassifiedDocuments, CodeRepoLoadMode, CognifyInput, DEFAULT_LEDGER_USER_ID,
    DynamicExtractionData, ExtractedChunks, ExtractedGraphData, LedgerIdentity, PersistHandoff,
    SummarizedChunks, SummarizedData, add_data_points, build_cognify_pipeline, classify_documents,
    cognify, create_web_page_nodes, extract_chunks_from_documents, extract_dlt_fk_edges,
    extract_dynamic_graphs_from_data, extract_graph_from_data, make_add_data_points_task,
    make_classify_documents_task, make_cognify_documents_task,
    make_cognify_documents_task_with_ranks, make_extract_chunks_task,
    make_extract_graph_and_summarize_task, make_extract_graph_and_summarize_task_with_rank,
    make_extract_graph_task, make_summarize_text_task, run_code_graph_pipeline, summarize_text,
};
