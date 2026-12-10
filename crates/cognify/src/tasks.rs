//! Cognify pipeline tasks — individual steps of the cognify process.
//!
//! Matches the Python SDK task breakdown:
//! 1. [`classify_documents`] — Data items → Documents
//! 2. [`extract_chunks_from_documents`] — Documents → DocumentChunks
//! 3. [`extract_graph_from_data`] — Chunks → Chunks + entities/edges (stored in graph DB)
//! 4. [`summarize_text`] — + summaries via LLM
//! 5. [`add_data_points`] — embeddings + vector indexing → [`CognifyResult`]
//!
//! There is no separate temporal pipeline: as in Python (since cognee 1.6.3),
//! the default graph extraction writes dates as `Timestamp` nodes, which the
//! TEMPORAL search type reranks by.
//!
//! Public surface:
//! - Intermediate types: [`CognifyInput`], [`ClassifiedDocuments`],
//!   [`ExtractedChunks`], [`ExtractedGraphData`], [`SummarizedChunks`],
//!   [`SummarizedData`]
//! - Task implementations (free functions)
//! - [`TypedTask`] factories: [`make_classify_documents_task`], etc.
//! - Pipeline builder: [`build_cognify_pipeline`]

use cognee_database::RelationalDb;
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use chrono::Utc;
use cognee_chunking::{
    ChunkContext, Chunker, CsvChunker, NAMESPACE_OID, TextChunker, TokenCountMode, TokenCounterKind,
};
use cognee_core::{
    CpuPool, DatasetLocks, Pipeline, PipelineBuilder, PipelineContext, TaskContextBuilder,
    TypedTask, Value,
};
use cognee_database::{PipelineRunRepository, PipelineRunStatus};
use cognee_embedding::engine::EmbeddingEngine;
use cognee_graph::{EdgeData, GraphDBTrait};
#[cfg(feature = "audio-loader")]
use cognee_ingestion::loaders::audio::AudioLoader;
#[cfg(feature = "image-loader")]
use cognee_ingestion::loaders::image::ImageLoader;
use cognee_ingestion::loaders::{LoaderOutput, LoaderRegistry};
use cognee_llm::{GenerationOptions, Llm, Message, MessageRole};
use cognee_models::{
    DLT_ROW_TYPE, Data, Document, DocumentChunk, EdgeType, Embedding, IndexRefs,
    classify_documents as model_classify_documents, index_schema_payload,
};
use cognee_ontology::OntologyResolver;
use cognee_storage::StorageTrait;
use cognee_utils::sanitize::{sanitize_str, sanitize_string};
use cognee_vector::{BulkLoadGuard, VectorDB, VectorPoint};
use serde::Serialize;
use serde_json::json;
use tracing::{debug, info, warn};
use url::Url;
use uuid::Uuid;

use crate::chunk_dispatch::{ChunkCall, dispatch_chunk_calls};
use crate::config::{ChunkAttachment, CognifyConfig, ExtractionStrategy};
use crate::dynamic_graph::{
    DynamicDataPoint, DynamicGraph, DynamicGraphSchema, StoredDynamicGraph,
    store_dynamic_graph_batch,
};
use crate::error::CognifyError;
use crate::fact_extraction::{FactExtractor, KnowledgeGraph, default_graph_prompt_with_hints};
use crate::failure::{
    FailurePolicy, FailureReport, FailureStage, FailureStop, RollbackScope, StageFailure,
};
use crate::graph_backend::{ChunkGraphExtractor, ChunkRef, ExtractionContext, GraphBackendError};
use crate::graph_integration::{
    ArtifactProducers, Expansion, GraphEdgePair, GraphNodePair, TimestampNode,
    deduplicate_nodes_and_edges, expand_extracted_graphs_by_unit, extraction_units,
    retrieve_existing_edges,
};
use crate::pipeline::{CognifyResult, IndexedFieldsStats};
use crate::rollback;
use crate::stored_node::StoredNode;
use crate::summarization::{SummaryExtractor, TextSummary};
use cognee_models::DataPoint;

// ---------------------------------------------------------------------------
// Intermediate types
// ---------------------------------------------------------------------------

/// Input to the cognify pipeline.
///
/// Wraps all data items for a dataset along with the dataset identifier
/// and optional user/tenant context.
#[derive(Debug, Clone)]
pub struct CognifyInput {
    pub data_items: Vec<Data>,
    pub dataset_id: Uuid,
    /// Optional user ID (owner of the pipeline run).
    pub user_id: Option<Uuid>,
    /// Optional tenant ID for multi-tenant isolation.
    pub tenant_id: Option<Uuid>,
}

/// Output of [`classify_documents`]: classified documents ready for chunking.
#[derive(Debug, Clone)]
pub struct ClassifiedDocuments {
    pub documents: Vec<Document>,
    /// Items dropped for an unmappable extension. Seeds the report the
    /// chunking stage carries forward, so an unclassifiable file reaches the
    /// run result as a failure instead of silently vanishing.
    pub failures: FailureReport,
    pub dataset_id: Uuid,
    pub user_id: Option<Uuid>,
    pub tenant_id: Option<Uuid>,
}

/// Output of [`extract_chunks_from_documents`]: text chunks ready for graph extraction.
#[derive(Debug, Clone)]
pub struct ExtractedChunks {
    pub chunks: Vec<DocumentChunk>,
    /// Classified documents — carried forward so downstream tasks (e.g. DLT
    /// filtering in [`extract_graph_from_data`]) can inspect document metadata.
    pub documents: Vec<Document>,
    pub dataset_id: Uuid,
    pub user_id: Option<Uuid>,
    pub tenant_id: Option<Uuid>,
    /// Everything that went wrong so far, collected rather than propagated.
    ///
    /// Written by the chunking stage and forwarded verbatim by every stage
    /// after it, so the run result carries the complete list. See
    /// [`crate::failure`].
    pub failures: FailureReport,
}

/// Output of graph extraction: chunks plus extracted entities and edges.
///
/// Inside the cognify pipeline nothing in it has been stored yet: the
/// extraction stage only builds it, and the persistence step
/// ([`add_data_points`], through [`crate::persist`]) writes all of it. Only the
/// standalone [`extract_graph_from_data`] stores the extraction artifacts
/// itself before returning one.
///
/// # Stability
///
/// `#[non_exhaustive]`: this is a stage output the pipeline **produces** and
/// callers **read**; constructing one outside this crate is not a supported
/// use, and nothing outside does (the only out-of-crate mention is a doc
/// comment). It gains `backend_summaries` in the same change that adds this
/// attribute — taking the break once, here, is cheaper than taking it again on
/// the next field. Reading fields and `Clone` are unaffected, and every
/// in-crate struct literal keeps compiling because `#[non_exhaustive]` binds
/// only outside the defining crate.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct ExtractedGraphData {
    pub chunks: Vec<DocumentChunk>,
    /// Classified documents — carried forward for DLT FK edge extraction.
    pub documents: Vec<Document>,
    pub entities: Vec<GraphNodePair>,
    /// Timestamp nodes extracted alongside the entities. Each producing
    /// chunk's `contains` already names them.
    pub timestamps: Vec<TimestampNode>,
    pub edges: Vec<GraphEdgePair>,
    /// Edges this run produced that an earlier run already wrote to the graph
    /// (see [`Expansion::split_existing_edges`]). They are ownership-only: they
    /// get ledger rows, and no graph or vector write.
    pub claimed_existing_edges: Vec<GraphEdgePair>,
    /// What the persistence step needs besides the above: the WebPage /
    /// WebSite artifacts of the URL documents, when
    /// [`CognifyConfig::create_web_page_nodes`] is on, and the entities' graph
    /// view. Empty when not built by the pipeline's extraction stage.
    pub handoff: PersistHandoff,
    /// Every chunk that produced each merged entity and edge. Carried through
    /// to [`provenance_rows`], which turns it into one ownership row per
    /// (artifact, data item). Not serialized anywhere — see
    /// [`ArtifactProducers`].
    pub producers: ArtifactProducers,
    /// Runtime custom graphs awaiting the ordinary persistence stage.
    pub dynamic_graphs: Vec<AttributedDynamicGraph>,
    /// Summaries a [`crate::graph_backend::ChunkGraphExtractor`] produced from
    /// the graphs above. Empty on the LLM path, and empty whenever the
    /// configured backend does not report
    /// [`ChunkGraphExtractor::summarizes_chunks`].
    ///
    /// # Ordering — **not** positionally parallel to [`Self::chunks`]
    ///
    /// This is a *sparse* list, not a per-chunk one. It is ordered by the chunk
    /// each summary came from, in the order those chunks were handed to the
    /// backend, but three kinds of chunk in [`Self::chunks`] contribute no
    /// entry at all:
    ///
    /// * DLT chunks, which are filtered out above the extraction branch and
    ///   never reach the backend;
    /// * chunks whose extraction failed, which have no graph to summarize;
    /// * chunks the backend declined — [`ChunkGraphExtractor::summarize_chunk`]
    ///   returning empty or whitespace records no `TextSummary`.
    ///
    /// So `backend_summaries.len() <= chunks.len()`, and zipping the two would
    /// silently attribute summaries to the wrong chunks. Associate a summary
    /// with its chunk through [`TextSummary::made_from`], which carries that
    /// chunk's id (and `TextSummary::base.id` is `uuid5(chunk_id,
    /// b"TextSummary")`, so the id alone identifies the pairing too).
    ///
    /// They travel with the graphs rather than being produced by
    /// [`summarize_text`] because that stage reads [`ExtractedChunks`] and runs
    /// *concurrently* with this one — it can never see a per-chunk graph.
    /// `merge_graph_and_summaries` folds these into
    /// [`SummarizedData::summaries`], where they are indistinguishable from
    /// LLM-produced ones.
    pub backend_summaries: Vec<TextSummary>,
    pub dataset_id: Uuid,
    pub user_id: Option<Uuid>,
    pub tenant_id: Option<Uuid>,
    /// Forwarded from [`ExtractedChunks::failures`], plus this stage's own
    /// graph-extraction failures.
    pub failures: FailureReport,
}

/// Output of [`summarize_text`]: the summaries, and nothing else.
///
/// Summarization reads chunk text only — it has never had a data dependency on
/// graph extraction, and used to consume [`ExtractedGraphData`] purely because
/// that is what the stage in front of it handed over. Typing it over
/// [`ExtractedChunks`] is what lets
/// [`make_extract_graph_and_summarize_task`] run the two concurrently, the way
/// Python's `extract_graph_and_summarize.py:22` gathers them.
///
/// [`Self::failures`] holds **only this stage's own** failures, not the run's
/// history: the sibling branch is carrying the same upstream report forward and
/// the two are folded back together with [`FailureReport::absorb`], which would
/// double-count anything present on both sides.
#[derive(Debug, Clone)]
pub struct SummarizedChunks {
    pub summaries: Vec<TextSummary>,
    /// Summarization's own failures and undispatched items. See the type-level
    /// note — this is deliberately not seeded from the input's report.
    pub failures: FailureReport,
}

/// Output of the fused extract-and-summarize stage: graph data plus generated
/// summaries.
#[derive(Debug, Clone)]
pub struct SummarizedData {
    pub chunks: Vec<DocumentChunk>,
    /// Classified documents — carried forward for DLT FK edge extraction.
    pub documents: Vec<Document>,
    pub entities: Vec<GraphNodePair>,
    /// Forwarded verbatim from [`ExtractedGraphData::timestamps`].
    pub timestamps: Vec<TimestampNode>,
    pub edges: Vec<GraphEdgePair>,
    /// Forwarded verbatim from [`ExtractedGraphData::claimed_existing_edges`]:
    /// ownership rows only.
    pub claimed_existing_edges: Vec<GraphEdgePair>,
    /// Forwarded verbatim from [`ExtractedGraphData::handoff`].
    pub handoff: PersistHandoff,
    /// Forwarded verbatim from [`ExtractedGraphData::producers`].
    pub producers: ArtifactProducers,
    /// Runtime custom graphs forwarded from extraction.
    pub dynamic_graphs: Vec<AttributedDynamicGraph>,
    pub summaries: Vec<TextSummary>,
    pub dataset_id: Uuid,
    pub user_id: Option<Uuid>,
    pub tenant_id: Option<Uuid>,
    /// Forwarded from [`ExtractedGraphData::failures`], plus this stage's own
    /// summarization failures.
    pub failures: FailureReport,
}

/// A custom runtime graph together with the chunk and source item that
/// produced it. Attribution travels with the graph so filtering failed items
/// cannot separate artifacts from their ownership identity.
#[derive(Debug, Clone)]
pub struct AttributedDynamicGraph {
    pub graph: DynamicGraph,
    pub chunk_id: Uuid,
    pub data_id: Uuid,
}

/// Output of runtime-schema graph extraction before attachment and storage.
#[derive(Debug, Clone)]
pub struct DynamicExtractionData {
    pub graphs: Vec<AttributedDynamicGraph>,
    pub failures: FailureReport,
    /// Failed and unreached data items a `FailFast` abort excluded. Their
    /// graphs are already dropped; the caller must drop their chunks and
    /// documents too, so a partially extracted file never reaches storage.
    /// Empty unless the run aborted.
    pub excluded_items: HashSet<Uuid>,
}

// ---------------------------------------------------------------------------
// Ownership-ledger identity
// ---------------------------------------------------------------------------

/// The owner recorded on ownership rows when the caller identified no user.
///
/// Python resolves the same case one layer up — `run_pipeline.py:75` and
/// `run_tasks.py:62` both do `user = await get_default_user()` before any task
/// sees the context — so `add_data_points`'s `if user and …` guard never fires
/// on a real run there. Rust's entry points resolve a user too (every CLI
/// command reads `settings.default_user_id`), so this fallback is reached only
/// by a library caller that passed `user_id: None` directly.
///
/// The value is `settings.default_user_id`'s own default. `cognee-cognify`
/// cannot read `Settings` — `cognee-lib` depends on this crate, not the other
/// way round — so the constant is duplicated here and pinned by
/// `crates/lib/tests/default_ledger_user.rs`, which fails if the setting's
/// default ever moves.
pub const DEFAULT_LEDGER_USER_ID: Uuid = Uuid::nil();

/// Who and what an ownership row is attributed to.
///
/// Constructed once per persistence site from the stage input and the pipeline
/// context, so the sites that write ownership rows cannot drift apart and the
/// default-user resolution happens in exactly one place. `pub` because it
/// appears in the signatures of the `pub` tasks [`create_web_page_nodes`] and
/// [`extract_dlt_fk_edges`].
#[derive(Debug, Clone, Copy)]
pub struct LedgerIdentity {
    pub(crate) tenant_id: Option<Uuid>,
    pub(crate) user_id: Uuid,
    pub(crate) dataset_id: Uuid,
    /// The run that created the artifacts these rows name. `None` only when the
    /// task is driven outside a pipeline executor — a NULL run id means
    /// "predates ownership tracking, permanently exempt from sweeping", which
    /// is the honest value for an artifact no run created.
    pub(crate) pipeline_run_id: Option<Uuid>,
}

impl LedgerIdentity {
    /// Resolve the identity every ownership row written by one persistence site
    /// carries.
    ///
    /// An absent `user_id` resolves to [`DEFAULT_LEDGER_USER_ID`] rather than
    /// suppressing the write: the ledger is what makes an artifact reachable,
    /// so it is always written.
    pub fn new(
        tenant_id: Option<Uuid>,
        user_id: Option<Uuid>,
        dataset_id: Uuid,
        pipeline_run_id: Option<Uuid>,
    ) -> Self {
        if pipeline_run_id.is_none() {
            warn!(
                dataset_id = %dataset_id,
                "recording artifact ownership with no pipeline run id — the rows are \
                 permanently exempt from run-scoped queries. Expected only when a task \
                 is driven outside a pipeline executor."
            );
        }
        Self {
            tenant_id,
            user_id: user_id.unwrap_or(DEFAULT_LEDGER_USER_ID),
            dataset_id,
            pipeline_run_id,
        }
    }
}

// ---------------------------------------------------------------------------
// Task 1: classify_documents
// ---------------------------------------------------------------------------

/// Classify Data items into typed Documents (Task 1).
///
/// One `Document` per item, by extension; an extension the table does not
/// list is read as text, as Python's `document_class_for` does
/// (`classify_documents.py:131`, SDK-1694 O10). An item whose bytes the text
/// loader cannot decode fails later, in [`extract_chunks_from_documents`], as
/// Python's `TextDocument.read` raises there.
///
/// The one exception is a legacy binary row
/// ([`cognee_models::is_legacy_binary_row`]: raw bytes an earlier Rust `add`
/// stored without a loader). It is not classified, not read and not failed:
/// it is recorded as unreached, so it is never marked complete, never blocks
/// the other items under fail-fast, and does not fail the run. Deleting or
/// re-adding it is the remedy.
pub fn classify_documents(
    input: &CognifyInput,
    failure_policy: FailurePolicy,
) -> Result<ClassifiedDocuments, CognifyError> {
    let mut failures = FailureReport::with_policy(&failure_policy);
    let (legacy, readable): (Vec<&Data>, Vec<&Data>) = input
        .data_items
        .iter()
        .partition(|item| cognee_models::is_legacy_binary_row(item));
    for item in &legacy {
        warn!(
            data_id = %item.id,
            extension = %item.extension,
            location = %item.raw_data_location,
            "a legacy binary row (raw bytes stored without a loader by an earlier \
             cognee-rs add) is skipped; delete it or re-add the file"
        );
        failures.mark_unreached(item.id);
    }
    let documents: Vec<Document> = if legacy.is_empty() {
        model_classify_documents(&input.data_items)
    } else {
        let readable: Vec<Data> = readable.into_iter().cloned().collect();
        model_classify_documents(&readable)
    };
    info!(
        doc_count = documents.len(),
        skipped_legacy = legacy.len(),
        "documents classified"
    );

    Ok(ClassifiedDocuments {
        documents,
        failures,
        dataset_id: input.dataset_id,
        user_id: input.user_id,
        tenant_id: input.tenant_id,
    })
}

// ---------------------------------------------------------------------------
// Task 2: extract_chunks_from_documents
// ---------------------------------------------------------------------------

/// How much of a text document of unknown type [`chunk_one_document`] checks
/// for UTF-8 before reading the rest: Python's block size
/// (`TextDocument.read`, `file.read(1000000)`), in bytes.
const UTF8_PROBE_BYTES: usize = 1_000_000;

/// Fail unless `prefix` is valid UTF-8, allowing a sequence the cut split at
/// its end. The message is the text loader's, so the item fails the same way
/// whether the bad bytes are in the prefix or after it.
fn utf8_prefix_check(prefix: &[u8]) -> Result<(), CognifyError> {
    match std::str::from_utf8(prefix) {
        Ok(_) => Ok(()),
        // `error_len() == None`: the input ended inside a sequence, which a
        // prefix cut can do to valid text.
        Err(e) if e.error_len().is_none() => Ok(()),
        Err(e) => Err(CognifyError::ChunkingError(
            cognee_ingestion::loaders::LoaderError::InvalidUtf8(e.to_string()).to_string(),
        )),
    }
}

/// Chunk one classified document.
///
/// Split out of [`extract_chunks_from_documents`] so the per-document work has
/// exactly one fallible boundary: everything that can go wrong for a single
/// file — storage `retrieve`, UTF-8 decode, an unregistered document type, the
/// loader's own `extract`, the chunker — surfaces here as one `Err` the caller
/// records against the file rather than propagating out of the batch.
///
/// `chunker` is the selected chunker (see [`CognifyConfig::chunker`]); `None`
/// keeps the default per-format dispatch — [`TextChunker`] for loader text,
/// [`CsvChunker`] for loader rows. Every chunk a chunker cuts carries its
/// `chunker_id`. A DLT row and a loader's `LoaderOutput::SingleChunk`, which
/// no chunker cuts (the selected or custom chunker is bypassed), carry none.
#[allow(clippy::too_many_arguments)]
async fn chunk_one_document(
    document: &Document,
    storage: &dyn StorageTrait,
    max_chunk_size: usize,
    counter: &(dyn cognee_chunking::TokenCounter + Send + Sync),
    token_count_mode: TokenCountMode,
    db: Option<&dyn RelationalDb>,
    loader_registry: &LoaderRegistry,
    chunker: Option<&dyn Chunker>,
) -> Result<Vec<DocumentChunk>, CognifyError> {
    // A text document of unknown type (an extension the table does not list,
    // read as text since SDK-1694 O10) may be a large binary. Check its start
    // before reading all of it, so such a file fails at once, as Python's
    // `TextDocument.read` fails at the first block it cannot decode
    // (`TextDocument.py:15-17`, 1,000,000 characters per block). The text
    // loader still decodes the whole file strictly afterwards.
    if document.document_type == cognee_models::FALLBACK_DOC_TYPE
        && cognee_models::doc_type_for_extension(&document.extension).is_none()
    {
        let prefix = storage
            .retrieve_prefix(&document.raw_data_location, UTF8_PROBE_BYTES)
            .await
            .map_err(|e| CognifyError::ChunkingError(e.to_string()))?;
        utf8_prefix_check(&prefix)?;
    }

    let content_bytes = storage
        .retrieve(&document.raw_data_location)
        .await
        .map_err(|e| CognifyError::ChunkingError(e.to_string()))?;

    // ---- DLT short-circuit ----
    // DLT documents emit exactly one `DltRow` chunk with cut_type="dlt_row".
    // No word/sentence/paragraph chunking. Mirrors Python DltSourceDocument.read():
    // the row is its own graph type and indexes into `DltRow_text`, not
    // `DocumentChunk_text`.
    if document.document_type == "dlt_row" {
        let text = String::from_utf8(content_bytes)
            .map_err(|e| CognifyError::ChunkingError(e.to_string()))?;
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return Ok(vec![]);
        }
        let word_count = counter.count_tokens(trimmed);
        let mut chunk = DocumentChunk::dlt_row(
            dlt_row_chunk_id(document.base.id),
            dlt_row_name(document),
            trimmed.to_string(),
            word_count,
            0, // chunk_index
            document.base.id,
        );
        if document.base.belongs_to_set.is_some() {
            chunk.base.belongs_to_set = document.base.belongs_to_set.clone();
        }
        // Propagate importance_weight (always Some after classify) — unconditional.
        chunk.base.importance_weight = document.base.importance_weight;
        DocumentChunk::inherit_document_refs(std::slice::from_mut(&mut chunk), document);
        // Token count write-back
        if let Some(db) = db
            && let Err(e) = cognee_database::ProvenanceDb::update_data_token_count(
                db,
                document.data_id,
                word_count as i64,
            )
            .await
        {
            warn!(data_id = %document.data_id, "Failed to update token count: {e}");
        }
        return Ok(vec![chunk]);
    }

    // ---- Loader dispatch ----
    let loader = loader_registry
        .get(&document.document_type)
        .ok_or_else(|| CognifyError::UnsupportedDocumentType(document.document_type.clone()))?;

    let output = loader
        .extract(&content_bytes, document)
        .await
        .map_err(|e| CognifyError::ChunkingError(e.to_string()))?;

    // Scoped: the context borrows the (non-`Sync`) token counter, which must
    // not be held across the token-count `.await` below.
    let mut chunks = {
        let ctx = ChunkContext::new(document.base.id, max_chunk_size, counter)
            .with_mode(token_count_mode);
        let chunked = |default: &dyn Chunker, text: &str| {
            chunker
                .unwrap_or(default)
                .chunk_document(text, &ctx)
                .map_err(|e| CognifyError::ChunkingError(e.to_string()))
        };
        match output {
            LoaderOutput::Text(text) => chunked(&TextChunker, &text)?,
            // The rows are joined with "\n\n", the format `chunk_by_row` (and
            // Python's CSV document text) uses.
            LoaderOutput::Rows(rows) => chunked(&CsvChunker, &rows.join("\n\n"))?,
            LoaderOutput::SingleChunk { text, cut_type } => {
                let chunk_id = ctx.positional_chunk_id(0);
                let word_count = counter.count_tokens(&text);
                vec![DocumentChunk::new(
                    chunk_id,
                    text,
                    word_count,
                    0,
                    cut_type.to_string(),
                    document.base.id,
                )]
            }
        }
    };

    // Propagate belongs_to_set from Document to each DocumentChunk
    // Mirrors Python: document_chunk.belongs_to_set = document.belongs_to_set
    if document.base.belongs_to_set.is_some() {
        for chunk in &mut chunks {
            chunk.base.belongs_to_set = document.base.belongs_to_set.clone();
        }
    }

    // Propagate importance_weight from Document to each DocumentChunk
    // (always Some after classify) — unconditional, unlike belongs_to_set.
    for chunk in &mut chunks {
        chunk.base.importance_weight = document.base.importance_weight;
    }
    DocumentChunk::inherit_document_refs(&mut chunks, document);

    // Accumulate token count and write back to the Data record.
    // Mirrors Python: update_document_token_count(document.id, document_token_count)
    if let Some(db) = db {
        let document_token_count: i64 = chunks.iter().map(|c| c.chunk_size as i64).sum();
        if let Err(e) = cognee_database::ProvenanceDb::update_data_token_count(
            db,
            document.data_id,
            document_token_count,
        )
        .await
        {
            warn!(
                data_id = %document.data_id,
                "Failed to update token count: {e}"
            );
        }
    }

    Ok(chunks)
}

/// Extract text chunks from classified documents (Task 2).
///
/// For each document, reads content from storage and applies the
/// word → sentence → paragraph → text chunker hierarchy.
///
/// When `db` is `Some`, the accumulated token count for each document
/// is written back to the corresponding `Data` record, mirroring
/// Python's `update_document_token_count()`.
///
/// This is the only stage whose failure unit is the *file*. A document that
/// cannot be read or chunked is recorded in the returned
/// [`ExtractedChunks::failures`] and contributes neither chunks nor a
/// `Document` to the output — dropping the `Document` matters, because
/// [`add_data_points`] writes `Document` nodes to the graph, so a failed file
/// that kept its `Document` would leave an artifact behind and break invariant
/// I2. What happens next is `failure_policy`'s call:
///
/// * `FailFast` with any scope but `FailedItems` — the remaining documents are
///   marked unreached and the stage returns [`CognifyError::RunFailed`].
///   Nothing has been persisted, so there is nothing to preserve.
/// * `FailFast` + `FailedItems` — the remaining documents are marked unreached
///   and the stage returns `Ok` with the documents it already chunked, so the
///   files that completed can still travel down the rest of the pipeline and be
///   persisted.
/// * `RunToEnd` — keep going and collect every failing document.
#[allow(clippy::too_many_arguments)]
pub async fn extract_chunks_from_documents(
    input: &ClassifiedDocuments,
    storage: &dyn StorageTrait,
    max_chunk_size: usize,
    token_counter_kind: TokenCounterKind,
    token_count_mode: TokenCountMode,
    db: Option<&dyn RelationalDb>,
    loader_registry: &LoaderRegistry,
    failure_policy: FailurePolicy,
    chunker: Option<&dyn Chunker>,
) -> Result<ExtractedChunks, CognifyError> {
    let counter = token_counter_kind
        .build()
        .map_err(|e| CognifyError::ChunkingError(e.to_string()))?;
    let mut all_chunks = Vec::new();
    let mut kept_documents: Vec<Document> = Vec::new();
    // Seeded from the classified input so what an earlier stage recorded (a
    // code route's items) stays in the report.
    let mut failures = input.failures.clone();
    // Denominator counts everything handed to the run, including anything an
    // earlier stage left unreached — those never become `documents`. Counted from
    // `unreached_items`, which is never capped; `entries` is truncated at
    // `failure_report_cap`, so counting it would undercount the denominator
    // and could trip the no-survivor backstop on a run full of survivors.
    // Plus the items a code route took on ahead of classification (SDK-1053):
    // a repo item that loaded survives, one that failed is in the report.
    let item_total =
        input.documents.len() + failures.unreached_items().len() + failures.routed_items();

    for (index, document) in input.documents.iter().enumerate() {
        let outcome = chunk_one_document(
            document,
            storage,
            max_chunk_size,
            counter.as_ref(),
            token_count_mode,
            db,
            loader_registry,
            chunker,
        )
        .await;

        let chunks = match outcome {
            Ok(mut chunks) => {
                inherit_content_hash(&mut chunks, document);
                chunks
            }
            Err(e) => {
                warn!(
                    data_id = %document.data_id,
                    "chunking failed for document: {e}"
                );
                failures.record(StageFailure {
                    stage: FailureStage::Chunking,
                    data_id: document.data_id,
                    chunk_id: None,
                    error: e.to_string(),
                    fails_item: true,
                });

                if failure_policy.stop == FailureStop::FailFast {
                    for later in &input.documents[index + 1..] {
                        failures.mark_unreached(later.data_id);
                    }
                    // The denominators are set on every exit path, so the ratio
                    // and the "nothing survived" backstop can be evaluated on
                    // the report whatever happens next.
                    failures.note_totals(item_total, all_chunks.len());
                    if failure_policy.scope != RollbackScope::FailedItems {
                        return Err(CognifyError::RunFailed {
                            report: Box::new(failures),
                        });
                    }
                    // `FailedItems` keeps what has already been chunked so the
                    // complete files can still be persisted and marked.
                    return Ok(ExtractedChunks {
                        chunks: all_chunks,
                        documents: kept_documents,
                        dataset_id: input.dataset_id,
                        user_id: input.user_id,
                        tenant_id: input.tenant_id,
                        failures,
                    });
                }
                continue;
            }
        };

        all_chunks.extend(chunks);
        kept_documents.push(document.clone());
    }

    failures.note_totals(item_total, all_chunks.len());
    info!(total_chunks = all_chunks.len(), "chunking complete");
    Ok(ExtractedChunks {
        chunks: all_chunks,
        documents: kept_documents,
        dataset_id: input.dataset_id,
        user_id: input.user_id,
        tenant_id: input.tenant_id,
        failures,
    })
}

/// Copy the document's `source_content_hash` (its data item's content hash)
/// onto each of its chunks.
///
/// Python's chunking task reads the hash off its input Document
/// (`run_tasks_base._extract_content_hash`) and its provenance stamp writes it
/// on every chunk it yields (`run_tasks_base.py:132-147,203`). Rust copies it
/// here, once for both of `chunk_one_document`'s exits (DLT rows and loaded
/// text), so every later write of a chunk carries it whichever stage writes
/// it.
fn inherit_content_hash(chunks: &mut [DocumentChunk], document: &Document) {
    let Some(hash) = document.base.source_content_hash.as_deref() else {
        return;
    };
    for chunk in chunks {
        chunk.base.source_content_hash = Some(hash.to_string());
    }
}

// ---------------------------------------------------------------------------
// Task 3a: extract_graph_from_data — the first half of the fused stage built by
// `make_extract_graph_and_summarize_task`; `summarize_text` below is the other.
// ---------------------------------------------------------------------------

/// Which entities each chunk should list in its `contains` field.
///
/// Every chunk that *produced* an entity links to it, not only the chunk that
/// created it: merging keeps a single `metadata["chunk_id"]`, so keying off
/// that alone drops the `contains` edge from every later producing chunk and
/// leaves the merged entity at degree one — where `sweep_orphan_nodes`'
/// `get_degree_one_nodes("Entity")` reaps it out from under the files that
/// still reference it. Python's `_link_chunk_to_entity`
/// (`expand_with_nodes_and_edges.py:107-127`) runs for every (chunk, node)
/// pair and links them all.
///
/// Entities with no producer — ontology-derived nodes, and any caller that did
/// not build a producer set — fall back to the `metadata["chunk_id"]` stamp so
/// they behave exactly as before.
pub(crate) fn chunk_entity_links(
    nodes: &[GraphNodePair],
    timestamps: &[TimestampNode],
    producers: &ArtifactProducers,
) -> HashMap<Uuid, Vec<serde_json::Value>> {
    let mut chunk_entity_map: HashMap<Uuid, Vec<serde_json::Value>> = HashMap::new();

    // Every chunk that named a time links to its Timestamp node (Python
    // `_link_chunk_to_entity` runs for Timestamps too). They always have a
    // producer: expansion records one for every declaration.
    for node in timestamps {
        let timestamp_id = node.timestamp.base.id;
        let timestamp_ref = json!(timestamp_id.to_string());
        for chunk_id in producers.entity_chunks(timestamp_id) {
            chunk_entity_map
                .entry(*chunk_id)
                .or_default()
                .push(timestamp_ref.clone());
        }
    }

    for node_pair in nodes {
        let entity_ref = json!(node_pair.entity.base.id.to_string());
        let producing_chunks = producers.entity_chunks(node_pair.entity.base.id);

        if producing_chunks.is_empty() {
            if let Some(chunk_id_val) = node_pair.entity.base.get_metadata("chunk_id")
                && let Some(chunk_id_str) = chunk_id_val.as_str()
                && let Ok(chunk_id) = Uuid::parse_str(chunk_id_str)
            {
                chunk_entity_map
                    .entry(chunk_id)
                    .or_default()
                    .push(entity_ref);
            }
            continue;
        }

        for chunk_id in producing_chunks {
            chunk_entity_map
                .entry(*chunk_id)
                .or_default()
                .push(entity_ref.clone());
        }
    }

    chunk_entity_map
}

/// The date hints for every chunk, keyed by chunk id.
///
/// Computed once per document over that document's chunks in `chunk_index`
/// order ([`crate::temporal_hints::document_temporal_hints`]), so the rolling
/// base flows forward through the document and never crosses into another.
pub(crate) fn chunk_temporal_hints<'a>(
    chunks: impl IntoIterator<Item = &'a DocumentChunk>,
) -> HashMap<Uuid, Vec<String>> {
    let mut by_document: HashMap<Uuid, Vec<&DocumentChunk>> = HashMap::new();
    for chunk in chunks {
        by_document
            .entry(chunk.document_id)
            .or_default()
            .push(chunk);
    }
    let mut hints = HashMap::new();
    for mut document_chunks in by_document.into_values() {
        document_chunks.sort_by_key(|chunk| chunk.chunk_index);
        let texts: Vec<&str> = document_chunks.iter().map(|c| c.text.as_str()).collect();
        for (chunk, lines) in document_chunks
            .iter()
            .zip(crate::temporal_hints::document_temporal_hints(&texts))
        {
            if !lines.is_empty() {
                hints.insert(chunk.base.id, lines);
            }
        }
    }
    hints
}

/// What one backend-driven extraction pass produced.
struct BackendExtraction {
    /// `(chunk_id, graph)` for every chunk that succeeded, in input order.
    graphs: Vec<(Uuid, KnowledgeGraph)>,
    /// Backend-produced summaries, ordered by the chunk each came from but
    /// **sparse**: a failed chunk and a chunk the backend declined contribute
    /// none, so this is shorter than the input whenever either happens. Empty
    /// unless the backend reports `summarizes_chunks()`.
    summaries: Vec<TextSummary>,
    /// `Some(n)` once a FailFast abort fired, naming the first chunk index
    /// (into `chunks`) that was never dispatched. The caller marks every
    /// chunk from there on unreached, as the LLM stream marks the chunks it
    /// skipped.
    aborted_at: Option<usize>,
}

/// Drive a [`ChunkGraphExtractor`] over `chunks`, in `batch_size` batches,
/// with the LLM stream's ordering, failure recording and FailFast semantics.
///
/// The LLM paths no longer batch: they send every chunk through one stream
/// (`dispatch_chunk_calls`). This path keeps its batches until extraction is
/// assembled per document (SDK-1694 O4b), because a backend is handed a whole
/// batch per call.
///
/// Ordering needs no stream machinery here — the backend returns a `Vec` that
/// is zipped positionally onto the batch — which is exactly why the arity check
/// is load-bearing rather than defensive: a short or long result would attach
/// graphs to the wrong chunks and nothing downstream would notice.
///
/// `enable_summarization` is the run's [`CognifyConfig::enable_summarization`]
/// flag; a backend only summarizes when it reports
/// [`ChunkGraphExtractor::summarizes_chunks`] *and* the flag is on.
///
/// Batches are dispatched **sequentially**, one `extract_graphs` call at a
/// time: [`CognifyConfig::max_parallel_extractions`] bounds the LLM path and is
/// deliberately not applied here, since a backend is in-process and owns its
/// own parallelism (see that field's docs).
///
/// Failures arrive at two granularities and are recorded at both, which is what
/// makes a backend run fail the same way an LLM run does:
///
/// * A [`crate::graph_backend::ChunkExtractionError`] in one chunk's result
///   slot becomes one [`StageFailure`] with `fails_item: true` against that
///   chunk and its document. Its siblings in the same batch keep their graphs
///   and are persisted — the LLM stream loses exactly one chunk in the same
///   situation, and so does this.
/// * An outer [`GraphBackendError`] is a whole-batch failure and is charged to
///   every chunk in the batch. That is the right shape for "the model will not
///   load", and the wrong shape for one bad chunk, which is why the trait
///   documents the distinction so firmly: `chunks_per_batch` defaults to 2000,
///   so a realistic run is one batch and a misfiled whole-batch error fails
///   every document in it.
///
/// Either way the chunk-failure ratio, the abort-time partition and the
/// item-scoped sweep see the same shape they see on the LLM path. A
/// [`GraphBackendError::ArityMismatch`] is a backend defect rather than a data
/// failure and returns `Err`: nothing has been persisted at this point in the
/// stage.
#[allow(clippy::too_many_arguments)]
async fn extract_graphs_via_backend(
    backend: &dyn ChunkGraphExtractor,
    chunks: &[DocumentChunk],
    documents: &[Document],
    ontology: &dyn OntologyResolver,
    dataset_id: Uuid,
    batch_size: usize,
    enable_summarization: bool,
    failure_policy: &FailurePolicy,
    failures: &mut FailureReport,
) -> Result<BackendExtraction, CognifyError> {
    let ctx = ExtractionContext::new(documents, ontology, dataset_id);
    // `enable_summarization` gates this exactly as it gates the LLM summarizer
    // (`summarize_text`): a backend that *can* summarize still must not when the
    // run has summarization switched off, or the caller pays to embed and index
    // summaries it asked not to have.
    let summarizes = enable_summarization && backend.summarizes_chunks();
    let mut out = BackendExtraction {
        graphs: Vec::with_capacity(chunks.len()),
        summaries: Vec::new(),
        aborted_at: None,
    };

    for (batch_idx, batch) in chunks.chunks(batch_size).enumerate() {
        let refs: Vec<ChunkRef<'_>> = batch
            .iter()
            .map(|chunk| ChunkRef::new(chunk.base.id, chunk.document_id, &chunk.text))
            .collect();

        // Set by either granularity of failure, and read once after the batch
        // is fully accounted for, so a FailFast abort reports every failure in
        // the batch that tripped it rather than only the first — as the LLM
        // stream collects every call already in flight.
        let mut batch_failed = false;

        match backend.extract_graphs(&refs, &ctx).await {
            Err(err @ GraphBackendError::ArityMismatch { .. }) => return Err(err.into()),
            Err(err) => {
                // Whole-batch failure: the call could not be served at all, so
                // every chunk in it is charged. A backend that reports one bad
                // chunk this way fails the whole batch for it — see the trait's
                // docs; the seam cannot tell the two apart from out here.
                for chunk in batch {
                    warn!(
                        data_id = %chunk.document_id,
                        chunk_id = %chunk.base.id,
                        "graph backend failed for chunk: {err}"
                    );
                    failures.record(StageFailure {
                        stage: FailureStage::GraphExtraction,
                        data_id: chunk.document_id,
                        chunk_id: Some(chunk.base.id),
                        error: err.to_string(),
                        fails_item: true,
                    });
                }
                batch_failed = true;
            }
            Ok(results) => {
                if results.len() != refs.len() {
                    return Err(GraphBackendError::ArityMismatch {
                        backend: backend.name().to_string(),
                        expected: refs.len(),
                        got: results.len(),
                    }
                    .into());
                }

                for (chunk, result) in batch.iter().zip(results) {
                    let graph = match result {
                        Ok(graph) => graph,
                        Err(err) => {
                            // Per-chunk failure: exactly one `StageFailure`,
                            // charged to this chunk's file. Everything else in
                            // the batch carries on, which is what the LLM stream
                            // does with a single failed extraction call.
                            warn!(
                                data_id = %chunk.document_id,
                                chunk_id = %chunk.base.id,
                                "graph backend failed for chunk: {err}"
                            );
                            failures.record(StageFailure {
                                stage: FailureStage::GraphExtraction,
                                data_id: chunk.document_id,
                                chunk_id: Some(chunk.base.id),
                                error: err.to_string(),
                                fails_item: true,
                            });
                            batch_failed = true;
                            continue;
                        }
                    };

                    if summarizes {
                        let chunk_ref =
                            ChunkRef::new(chunk.base.id, chunk.document_id, &chunk.text);
                        let text = backend.summarize_chunk(&chunk_ref, &graph);
                        if text.trim().is_empty() {
                            debug!(
                                chunk_id = %chunk.base.id,
                                "graph backend '{}' produced no summary for this chunk",
                                backend.name()
                            );
                        } else {
                            // `TextSummary::new` derives uuid5(chunk_id, b"TextSummary"),
                            // byte-identical to Python and to the LLM path.
                            let mut summary = TextSummary::new(
                                chunk.base.id,
                                text,
                                None,
                                backend.name().to_string(),
                            );
                            // Parity with `SummaryExtractor::summarize_chunks`
                            // (summarization/extractor.rs — summarize_text.py:79,81).
                            // Without these two the summary loses its NodeSet scope and
                            // drops out of every node_name-scoped search.
                            summary.base.importance_weight = chunk.base.importance_weight;
                            summary.base.belongs_to_set = chunk.base.belongs_to_set.clone();
                            summary.base.source_content_hash =
                                chunk.base.source_content_hash.clone();
                            out.summaries.push(summary);
                        }
                    }
                    out.graphs.push((chunk.base.id, graph));
                }

                info!(
                    "Processed graph extraction batch {}/{} ({} chunks) via backend '{}'",
                    batch_idx + 1,
                    chunks.len().div_ceil(batch_size),
                    batch.len(),
                    backend.name()
                );
            }
        }

        if batch_failed && failure_policy.stop == FailureStop::FailFast {
            out.aborted_at = Some((batch_idx + 1) * batch_size);
            break;
        }
    }

    Ok(out)
}

/// Extract knowledge graphs from chunks via LLM, integrate them, and store the
/// extraction artifacts (Task 3, standalone).
///
/// [`build_extracted_graph`] followed by the extraction part of the
/// persistence layer: the ownership rows of the entities, Timestamps,
/// EntityTypes, semantic edges and claimed existing edges, then the entity,
/// Timestamp and EntityType nodes, then the semantic edges — every node before
/// any edge, so an ontology's `is_a` edges find the EntityType nodes they
/// name. Ownership is recorded in `db` *before* anything reaches the graph.
///
/// This is for a caller driving the stage by hand. The cognify pipeline does
/// not call it: its extraction stage only builds the graph, and the
/// persistence step writes it together with everything else
/// ([`crate::persist`]). Handing the result to [`add_data_points`] writes the
/// same artifacts a second time, which is an idempotent upsert.
#[allow(clippy::too_many_arguments)]
pub async fn extract_graph_from_data(
    input: &ExtractedChunks,
    llm: Arc<dyn Llm>,
    graph_db: Arc<dyn GraphDBTrait>,
    ontology_resolver: Arc<dyn OntologyResolver>,
    db: &dyn RelationalDb,
    // The run whose ownership rows these artifacts get. `None` when the stage
    // is driven outside a pipeline executor.
    pipeline_run_id: Option<Uuid>,
    config: &CognifyConfig,
    // See `build_extracted_graph`.
    user_label_override: Option<&str>,
    // See `build_extracted_graph`.
    task_rank: Option<i32>,
) -> Result<ExtractedGraphData, CognifyError> {
    let graph = build_extracted_graph(
        input,
        llm,
        Arc::clone(&graph_db),
        ontology_resolver,
        config,
        user_label_override,
        task_rank,
    )
    .await?;
    crate::persist::persist_extraction(
        db,
        graph_db.as_ref(),
        LedgerIdentity::new(
            input.tenant_id,
            input.user_id,
            input.dataset_id,
            pipeline_run_id,
        ),
        &graph,
    )
    .await?;
    Ok(graph)
}

/// Extract knowledge graphs from chunks via LLM and integrate them, without
/// writing anything.
///
/// Calls the LLM once per chunk to extract entities and relationships, every
/// chunk of the run through one stream bounded by
/// [`CognifyConfig::max_parallel_extractions`]. Then integrates: expands to
/// storage-layer types, splits off the edges the graph already holds (a read
/// of `graph_db`, the only I/O here besides the LLM), and deduplicates
/// in-memory. Every write is left to the persistence layer.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn build_extracted_graph(
    input: &ExtractedChunks,
    llm: Arc<dyn Llm>,
    graph_db: Arc<dyn GraphDBTrait>,
    ontology_resolver: Arc<dyn OntologyResolver>,
    config: &CognifyConfig,
    // Optional caller-supplied provenance user label. When `Some`, used
    // verbatim for the entity / EntityType / EdgeType pre-stamps inside
    // `expand_with_nodes_and_edges`. When `None`, falls back to the
    // string-form `user_id` (the only label `ExtractedChunks` carries).
    //
    // The pipeline-driven path threads through
    // `PipelineContext::user_label()` here so entities arrive at the
    // task body already stamped with the email-form label that the
    // provenance E2E test expects (locked decision 4 of
    // `docs/telemetry/05-datapoint-provenance.md`).
    user_label_override: Option<&str>,
    // 1-based pipeline position written to `topological_rank` on every
    // Entity / EntityType created below, at construction, so every later
    // write of them carries it. `None` leaves the rank at its `0` sentinel.
    // The cognify pipeline passes `None`: Python's extraction stamp writes no
    // rank on these nodes (see `stamp_entity_provenance`).
    task_rank: Option<i32>,
) -> Result<ExtractedGraphData, CognifyError> {
    if input.chunks.is_empty() {
        return Ok(ExtractedGraphData {
            chunks: input.chunks.clone(),
            documents: input.documents.clone(),
            entities: vec![],
            timestamps: vec![],
            edges: vec![],
            claimed_existing_edges: vec![],
            handoff: PersistHandoff::default(),
            producers: ArtifactProducers::default(),
            dynamic_graphs: vec![],
            backend_summaries: vec![],
            dataset_id: input.dataset_id,
            user_id: input.user_id,
            tenant_id: input.tenant_id,
            failures: input.failures.clone(),
        });
    }

    // Filter out DLT chunks — their graph is built deterministically by
    // extract_dlt_fk_edges from schema metadata, not by LLM extraction.
    // Python keeps them out of this task altogether: a DLT manifest takes its
    // own route (`cognify.py:599`, `get_dlt_tasks`), and
    // `extract_graph_from_data.py` filters nothing.
    let (dlt_chunks, non_dlt_chunks): (Vec<&DocumentChunk>, Vec<&DocumentChunk>) =
        input.chunks.iter().partition(|c| c.is_dlt_row());

    if !dlt_chunks.is_empty() {
        info!(
            "Skipping {} DLT chunks from LLM extraction ({} non-DLT chunks remain)",
            dlt_chunks.len(),
            non_dlt_chunks.len()
        );
    }

    // If only DLT chunks remain, return early with all chunks but no entities/edges
    if non_dlt_chunks.is_empty() {
        return Ok(ExtractedGraphData {
            chunks: input.chunks.clone(),
            documents: input.documents.clone(),
            entities: vec![],
            timestamps: vec![],
            edges: vec![],
            claimed_existing_edges: vec![],
            handoff: PersistHandoff::default(),
            producers: ArtifactProducers::default(),
            dynamic_graphs: vec![],
            backend_summaries: vec![],
            dataset_id: input.dataset_id,
            user_id: input.user_id,
            tenant_id: input.tenant_id,
            failures: input.failures.clone(),
        });
    }

    // Collect non-DLT chunks for LLM processing
    let chunks_for_extraction: Vec<DocumentChunk> = non_dlt_chunks.into_iter().cloned().collect();

    let failure_policy = config.failure_policy();
    let mut failures = input.failures.clone();
    let max_parallel = config.max_parallel_extractions.max(1);
    let mut all_graphs: Vec<(Uuid, KnowledgeGraph)> = Vec::new();
    // Backend-produced summaries, ordered by their chunk within
    // `chunks_for_extraction` but not one per chunk — see
    // `ExtractedGraphData::backend_summaries`. Empty unless a graph backend
    // reports `summarizes_chunks()`.
    let mut backend_summaries: Vec<TextSummary> = Vec::new();
    // Set once a FailFast abort has fired. The chunks it left undispatched
    // have already been marked unreached by then.
    let mut aborted = false;

    if let Some(backend) = config.graph_backend.as_ref() {
        // LLM-free path. Same ordering guarantee, the same per-chunk failure
        // records and the same FailFast abort as the LLM stream below, so the
        // abort-time partition and everything from graph building down is
        // reused unchanged. It still runs in `chunks_per_batch` batches, one
        // `extract_graphs` call at a time — see `extract_graphs_via_backend`.
        let outcome = extract_graphs_via_backend(
            backend.0.as_ref(),
            &chunks_for_extraction,
            &input.documents,
            ontology_resolver.as_ref(),
            input.dataset_id,
            config.chunks_per_batch,
            config.enable_summarization,
            &failure_policy,
            &mut failures,
        )
        .await?;
        all_graphs = outcome.graphs;
        backend_summaries = outcome.summaries;
        if let Some(first_unreached) = outcome.aborted_at {
            aborted = true;
            for chunk in chunks_for_extraction.iter().skip(first_unreached) {
                failures.mark_unreached(chunk.document_id);
            }
        }
    } else {
        // Date hints for the default prompt, computed per document over the
        // whole extraction set before any call is dispatched, so a chunk's
        // hints do not depend on which chunks it is sent alongside (Python
        // `_temporal_hints_for`). A custom prompt receives none, and neither
        // does the cascade, whose stages have their own prompts.
        let mut temporal_hints = if sends_temporal_hints(config) {
            chunk_temporal_hints(&chunks_for_extraction)
        } else {
            HashMap::new()
        };

        // One stream over every chunk of the run, at most `max_parallel` calls
        // in flight and no batch boundary: a slow chunk holds only its own
        // slot. A chunk's text is cloned when its call is about to start, so
        // peak duplicated text is O(`max_parallel`). The outcomes come back in
        // chunk order, which graph building depends on: within a unit, the
        // first declaration of an entity decides its type and description.
        let fact_extractor = FactExtractor::new(Arc::clone(&llm));
        let fail_fast = failure_policy.stop == FailureStop::FailFast;
        let outcomes = dispatch_chunk_calls(
            chunks_for_extraction.len(),
            max_parallel,
            fail_fast,
            "graph extraction",
            |index| {
                let chunk = &chunks_for_extraction[index];
                let hints = temporal_hints.remove(&chunk.base.id).unwrap_or_default();
                graph_extraction_call(&fact_extractor, config, &chunk.text, hints)
            },
            CognifyError::FactExtractionError,
        )
        .await;

        // Every failure that came back is recorded, in chunk order, before
        // the undispatched chunks are marked unreached: `mark_unreached` is a
        // no-op for a file already failed, so a file with a failed chunk stays
        // a failure whichever order its chunks were reached in.
        let mut skipped: Vec<Uuid> = Vec::new();
        for (chunk, outcome) in chunks_for_extraction.iter().zip(outcomes) {
            match outcome {
                ChunkCall::Done(Ok(graph)) => all_graphs.push((chunk.base.id, graph)),
                ChunkCall::Done(Err(e)) => {
                    warn!(
                        data_id = %chunk.document_id,
                        chunk_id = %chunk.base.id,
                        "graph extraction failed for chunk: {e}"
                    );
                    failures.record_error(
                        StageFailure {
                            stage: FailureStage::GraphExtraction,
                            data_id: chunk.document_id,
                            chunk_id: Some(chunk.base.id),
                            error: e.to_string(),
                            fails_item: true,
                        },
                        &e,
                    );
                    aborted |= fail_fast;
                }
                ChunkCall::Skipped => skipped.push(chunk.document_id),
            }
        }
        for document_id in &skipped {
            failures.mark_unreached(*document_id);
        }
        info!(
            "Extracted graphs from {} of {} chunks ({} never dispatched)",
            all_graphs.len(),
            chunks_for_extraction.len(),
            skipped.len()
        );
    }

    // ── The abort-time partition ────────────────────────────────────────────
    // At the moment of a FailFast abort nothing has been persisted — the stream
    // above accumulates every chunk's graph in memory and the first write of
    // any kind happens below. So "keep the results for the other files" is not
    // a matter of not-deleting; it takes deliberately persisting the finished
    // work before stopping. Files partition three ways:
    //
    //   complete  — every one of its non-DLT chunks was dispatched and none
    //               failed. Persisted below, and marked complete when the
    //               run ends.
    //   failed    — at least one chunk failed. Not persisted, left unmarked.
    //   unreached — a chunk was never dispatched. Not persisted, left
    //               unmarked.
    //
    // Only complete files are persisted, which is what keeps items
    // all-or-nothing. Failed and unreached files are indistinguishable to the
    // next run and both are simply redone.
    //
    // Under `RunToEnd` there is no partition and no filtering: the run persists
    // normally and the item-scoped sweep removes the failed files'
    // contributions afterwards, so one deletion path serves both cases.
    let mut complete_documents: Option<HashSet<Uuid>> = None;
    if aborted {
        if failure_policy.scope != RollbackScope::FailedItems {
            return Err(CognifyError::RunFailed {
                report: Box::new(failures),
            });
        }

        // A file is complete when it owns no failed chunk and no unreached one.
        // DLT-only files are trivially complete: their chunks never reach the
        // LLM at all.
        let excluded: HashSet<Uuid> = failures
            .failed_items()
            .iter()
            .chain(failures.unreached_items().iter())
            .copied()
            .collect();
        complete_documents = Some(
            input
                .documents
                .iter()
                .map(|d| d.base.id)
                .filter(|id| !excluded.contains(id))
                .collect(),
        );
    }

    // Reduce every downstream collection to the complete files. Everything
    // after this point — expansion, deduplication, the ownership rows, the
    // graph writes — then runs unchanged over exactly the artifacts that are
    // allowed to survive the abort.
    let (chunks_for_extraction, all_graphs, surviving_chunks, surviving_documents) =
        match &complete_documents {
            None => (
                chunks_for_extraction,
                all_graphs,
                input.chunks.clone(),
                input.documents.clone(),
            ),
            Some(complete) => {
                let kept_chunk_ids: HashSet<Uuid> = input
                    .chunks
                    .iter()
                    .filter(|c| complete.contains(&c.document_id))
                    .map(|c| c.base.id)
                    .collect();
                (
                    chunks_for_extraction
                        .into_iter()
                        .filter(|c| complete.contains(&c.document_id))
                        .collect::<Vec<_>>(),
                    all_graphs
                        .into_iter()
                        .filter(|(chunk_id, _)| kept_chunk_ids.contains(chunk_id))
                        .collect::<Vec<_>>(),
                    input
                        .chunks
                        .iter()
                        .filter(|c| complete.contains(&c.document_id))
                        .cloned()
                        .collect::<Vec<_>>(),
                    input
                        .documents
                        .iter()
                        .filter(|d| complete.contains(&d.base.id))
                        .cloned()
                        .collect::<Vec<_>>(),
                )
            }
        };

    // Build the graph (the existing-edge check follows, on the result).
    //
    // The string-form `user_id` is the best label we have at this
    // point in the pipeline-driven path — `ExtractedChunks` does not
    // carry `user_email`. The executor's downstream walk
    // (`PipelineContext::user_label()`, task 05-07) fills in the
    // email-form label later if the run has it; the pre-stamp's
    // `if dp.source_user.is_none()` guard then skips, so the more
    // specific value wins.
    let user_label_owned = user_label_override
        .map(|s| s.to_string())
        .or_else(|| input.user_id.as_ref().map(|id| id.to_string()));

    // Map each source chunk to its NodeSet `belongs_to_set` so extracted
    // entities inherit their chunk's NodeSet membership (parity with Python
    // `Entity(belongs_to_set=data_chunk.belongs_to_set)` in
    // expand_with_nodes_and_edges.py:227). Without this, a node_name-scoped
    // HYBRID_COMPLETION search drops every extracted entity. Chunks with no
    // NodeSet metadata are simply omitted.
    let chunk_node_sets: HashMap<Uuid, Vec<serde_json::Value>> = chunks_for_extraction
        .iter()
        .filter_map(|chunk| {
            chunk
                .base
                .belongs_to_set
                .as_ref()
                .map(|sets| (chunk.base.id, sets.clone()))
        })
        .collect();

    // Map each source chunk to its `importance_weight` so every extracted
    // EntityType / Entity / ontology node inherits it (parity with Python
    // `importance_weight=data_chunk.importance_weight` in
    // expand_with_nodes_and_edges.py:66,79,163,229). Default 0.5 when None,
    // matching Python's `DataPoint.importance_weight` default.
    let chunk_importance_weights: HashMap<Uuid, f64> = chunks_for_extraction
        .iter()
        .map(|chunk| (chunk.base.id, chunk.base.importance_weight.unwrap_or(0.5)))
        .collect();

    // One graph per unit — a data item, or a block of `chunks_per_batch`
    // chunks of it — with fresh maps, as Python builds them; merged after.
    // Within a unit the first declaration of an entity decides its description
    // and type; across units its types are combined and endpoints never match.
    let units = graph_units(&surviving_chunks, config.chunks_per_batch, all_graphs);
    let mut expansion = expand_extracted_graphs_by_unit(
        units,
        input.dataset_id,
        &chunk_node_sets,
        &chunk_importance_weights,
        Arc::clone(&ontology_resolver),
        user_label_owned.as_deref(),
        task_rank,
        config.endpoint_scope,
        config.ontology_mode,
        config.cpu_pool.as_ref().map(|pool| Arc::clone(&pool.0)),
    )
    .await
    .map_err(|error| CognifyError::Execute(format!("building the extracted graph: {error}")))?;

    // Which of the built edges the graph already holds, looked up on their
    // final ids and normalised labels, as Python's
    // `find_existing_edge_identities` does: those are claimed, not written
    // again. Keys built from the LLM's node ids missed every edge whose
    // entity id comes from a name that differs from the node id, every edge
    // to a Timestamp and every edge to an ontology-canonicalised entity.
    let existing_edges = retrieve_existing_edges(graph_db.as_ref(), &expansion.edges).await?;
    expansion.split_existing_edges(&existing_edges);
    let Expansion {
        nodes,
        edges,
        claimed_existing_edges,
        producers,
        stats: edge_resolution,
        timestamps,
        ..
    } = expansion;

    // Endpoint resolution is lossy: the model routinely emits edges referencing
    // node ids it never declared. Report the rate once per run rather than
    // leaving one log line per dropped edge as the only evidence.
    //
    // This counts endpoint resolution only. An edge that resolves here may
    // already be in the database, and was then claimed above rather than
    // written, so the resolved figure is an upper bound on what this pass
    // writes.
    //
    // The cross-chunk fields are not a loss report. Resolution is scoped to a
    // unit (one data item, or a block of `chunks_per_batch` chunks of it), so
    // an endpoint never matches a node of another document; within a unit it
    // can match a node an earlier chunk declared, unless
    // `cognify.cross_chunk_endpoints` is off. `cross_chunk` counts those
    // matches — what Python's chunk-local rule would drop — and
    // `max_cross_chunk_distance` how far back, within a unit, they reached.
    info!(
        attempted = edge_resolution.attempted,
        dropped = edge_resolution.dropped(),
        recovered_by_name = edge_resolution.resolved_by_name,
        cross_chunk = edge_resolution.resolved_cross_chunk(),
        cross_chunk_by_id = edge_resolution.resolved_by_id_cross_chunk,
        cross_chunk_by_name = edge_resolution.resolved_by_name_cross_chunk,
        max_cross_chunk_distance = edge_resolution.max_cross_chunk_distance,
        "Edge endpoint resolution: both endpoints resolved for {} of {} extracted edges; \
         {} endpoint(s) matched a node from an earlier chunk of the same unit \
         (max {} chunks back)",
        edge_resolution.attempted - edge_resolution.dropped(),
        edge_resolution.attempted,
        edge_resolution.resolved_cross_chunk(),
        edge_resolution.max_cross_chunk_distance
    );

    // Final deduplication pass (in-memory only after DB filtering)
    let mut dedup_result = deduplicate_nodes_and_edges(nodes, edges);
    // Python fills a blank `edge_text` in `add_data_points`; Rust stamps these
    // edges here, before the persistence layer's ledger and graph writes, which
    // must both see the text the `EdgeType` row is keyed on. Edges an earlier
    // run already wrote (`claimed_existing_edges`) keep the text they were
    // written with.
    stamp_extracted_edge_text(&mut dedup_result, &timestamps);

    // Build chunk_id → entity and Timestamp IDs mapping from the deduplicated
    // nodes.
    let chunk_entity_map = chunk_entity_links(&dedup_result.unique_nodes, &timestamps, &producers);

    // Populate DocumentChunk.contains with extracted entity IDs
    let mut updated_chunks = surviving_chunks;
    for chunk in &mut updated_chunks {
        if let Some(entity_ids) = chunk_entity_map.get(&chunk.base.id) {
            chunk.contains = entity_ids.clone();
        }
    }

    Ok(ExtractedGraphData {
        chunks: updated_chunks,
        documents: surviving_documents,
        entities: dedup_result.unique_nodes,
        timestamps,
        edges: dedup_result.unique_edges,
        // Edges an earlier run already put in the graph, which this run
        // produced too. They get ownership rows and nothing else — see the
        // `claimed_existing_edges` note on `expand_with_nodes_and_edges`. The
        // row is what makes `get_unique_edges_for_data` stop calling the edge
        // exclusive to the earlier file, so deleting that file no longer takes
        // the edge away from this one.
        claimed_existing_edges,
        handoff: PersistHandoff::default(),
        producers,
        dynamic_graphs: vec![],
        backend_summaries,
        dataset_id: input.dataset_id,
        user_id: input.user_id,
        tenant_id: input.tenant_id,
        failures,
    })
}

/// The extraction call for one chunk on the default `KnowledgeGraph` path,
/// owning everything it needs: built when the call is about to start, so the
/// chunk's text is cloned then. `hints` are the chunk's date hints (empty for
/// a custom prompt and for the cascade, whose stages have their own prompts).
pub(crate) fn graph_extraction_call(
    extractor: &FactExtractor,
    config: &CognifyConfig,
    text: &str,
    hints: Vec<String>,
) -> impl std::future::Future<Output = Result<KnowledgeGraph, CognifyError>> + Send + 'static + use<>
{
    let text = text.to_string();
    let extractor = extractor.clone();
    let prompt = config.custom_extraction_prompt.clone();
    let strategy = config.extraction_strategy;
    async move {
        match strategy {
            ExtractionStrategy::SinglePass => {
                extractor
                    .extract_facts_with_hints(&text, prompt.as_deref(), &hints)
                    .await
            }
            ExtractionStrategy::Cascade { rounds } => {
                crate::fact_extraction::cascade::cascade_extract(extractor.llm(), &text, rounds)
                    .await
            }
        }
    }
}

/// Whether the default path sends date hints: only with the default prompt
/// and the single-pass strategy.
pub(crate) fn sends_temporal_hints(config: &CognifyConfig) -> bool {
    config.custom_extraction_prompt.is_none()
        && config.extraction_strategy == ExtractionStrategy::SinglePass
}

/// The extraction call for one chunk on the runtime custom-schema path, built
/// when the call is about to start (see [`graph_extraction_call`]).
pub(crate) fn dynamic_graph_call(
    llm: &Arc<dyn Llm>,
    schema: &Arc<DynamicGraphSchema>,
    custom_prompt: Option<&str>,
    dataset_id: Uuid,
    text: &str,
    hints: &[String],
) -> impl std::future::Future<Output = Result<DynamicGraph, CognifyError>> + Send + 'static + use<>
{
    let text = text.to_string();
    let llm = Arc::clone(llm);
    let schema = Arc::clone(schema);
    let prompt = match custom_prompt {
        Some(prompt) => prompt.to_string(),
        None => default_graph_prompt_with_hints(hints)
            .unwrap_or_else(|| FactExtractor::default_graph_prompt().to_string()),
    };
    async move {
        let messages = vec![
            Message {
                role: MessageRole::System,
                content: prompt,
            },
            Message {
                role: MessageRole::User,
                content: text,
            },
        ];
        let validator = |answer: &serde_json::Value| {
            schema
                .materialize(answer, dataset_id)
                .map(|_| ())
                .map_err(|error| error.to_string())
        };
        let answer = llm
            .create_structured_output_with_messages_raw_validated(
                messages,
                schema.llm_schema(),
                Some(GenerationOptions {
                    temperature: None,
                    max_tokens: None,
                    ..Default::default()
                }),
                &validator,
            )
            .await
            .map_err(CognifyError::from_llm)?;
        schema
            .materialize(&answer, dataset_id)
            .map_err(|error| CognifyError::GraphExtractionError(error.to_string()))
    }
}

/// The error of a custom-schema extraction task that panicked or was
/// cancelled.
pub(crate) fn dynamic_task_error(message: String) -> CognifyError {
    CognifyError::GraphExtractionError(format!("dynamic graph extraction task failed: {message}"))
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct WebPageMetadata {
    url: String,
    domain: String,
}

/// The page a document was fetched from: Python's `_cognee.source_uri`, which
/// `add` writes for a URL (`ingest_data.py:92-100`). Only an `http(s)` URL
/// counts. The page title is not known: `add` keeps the raw page and does not
/// parse it.
fn parse_web_page_metadata(document: &Document) -> Option<WebPageMetadata> {
    let metadata = document.external_metadata.as_ref()?;
    let value: serde_json::Value = serde_json::from_str(metadata).ok()?;
    let url = value
        .get("_cognee")
        .and_then(|v| v.get("source_uri"))
        .and_then(|v| v.as_str())?;
    let parsed = Url::parse(url).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    let domain = parsed.host_str()?.to_ascii_lowercase();

    Some(WebPageMetadata {
        url: parsed.to_string(),
        domain,
    })
}

fn web_page_id(url: &str) -> Uuid {
    Uuid::new_v5(&Uuid::NAMESPACE_OID, format!("WebPage:{url}").as_bytes())
}

fn web_site_id(domain: &str) -> Uuid {
    Uuid::new_v5(
        &Uuid::NAMESPACE_OID,
        format!("WebSite:{}", domain.to_ascii_lowercase()).as_bytes(),
    )
}

fn first_chars(value: &str, limit: usize) -> String {
    value.chars().take(limit).collect()
}

fn document_content_preview(document_id: Uuid, chunks: &[DocumentChunk]) -> String {
    let mut preview = String::new();
    for chunk in chunks
        .iter()
        .filter(|chunk| chunk.document_id == document_id)
    {
        if !preview.is_empty() {
            preview.push('\n');
        }
        preview.push_str(&chunk.text);
        if preview.chars().count() >= 500 {
            break;
        }
    }
    first_chars(&preview, 500)
}

fn empty_edge_props() -> HashMap<Cow<'static, str>, serde_json::Value> {
    HashMap::new()
}

/// What the extraction stage hands the persistence step beyond the graph data
/// itself, carried on [`ExtractedGraphData::handoff`] and
/// [`SummarizedData::handoff`]. Opaque outside this crate; empty by default.
#[derive(Debug, Clone, Default)]
pub struct PersistHandoff {
    /// The WebPage / WebSite artifacts of the URL documents, built by
    /// [`web_page_artifacts`] when [`CognifyConfig::create_web_page_nodes`] is
    /// on.
    pub(crate) web_pages: Vec<WebPage>,
}

impl PersistHandoff {
    /// Whether there is nothing in it.
    pub fn is_empty(&self) -> bool {
        self.web_pages.is_empty()
    }
}

/// One URL document's WebPage, its WebSite, and the chunks sourced from it.
#[derive(Debug, Clone)]
pub(crate) struct WebPage {
    /// The document (data item) the page was fetched for.
    pub(crate) data_id: Uuid,
    pub(crate) page_id: Uuid,
    pub(crate) site_id: Uuid,
    pub(crate) url: String,
    pub(crate) domain: String,
    pub(crate) page_node: serde_json::Value,
    pub(crate) site_node: serde_json::Value,
    /// The document's chunks, in chunk order: each is `SOURCED_FROM` the page.
    pub(crate) chunk_ids: Vec<Uuid>,
}

/// Build the deterministic WebPage/WebSite artifacts of URL-sourced documents.
///
/// Uses only URL metadata carried on [`Document::external_metadata`], produced
/// by ingestion for URL inputs. Invalid JSON, non-URL metadata, unparsable URLs,
/// and non-HTTP(S) URLs are skipped. Pure: nothing is written.
pub(crate) fn web_page_artifacts(documents: &[Document], chunks: &[DocumentChunk]) -> Vec<WebPage> {
    if documents.is_empty() || chunks.is_empty() {
        return Vec::new();
    }
    documents
        .iter()
        .filter_map(|document| {
            let metadata = parse_web_page_metadata(document)?;
            let page_id = web_page_id(&metadata.url);
            let site_id = web_site_id(&metadata.domain);
            let page_node = json!({
                "id": page_id.to_string(),
                "type": "WebPage",
                "url": metadata.url,
                "content": document_content_preview(document.base.id, chunks),
            });
            let site_node = json!({
                "id": site_id.to_string(),
                "type": "WebSite",
                "domain": metadata.domain,
            });
            Some(WebPage {
                data_id: document.base.id,
                page_id,
                site_id,
                url: metadata.url,
                domain: metadata.domain,
                page_node,
                site_node,
                chunk_ids: chunks
                    .iter()
                    .filter(|chunk| chunk.document_id == document.base.id)
                    .map(|chunk| chunk.base.id)
                    .collect(),
            })
        })
        .collect()
}

/// The ownership rows of `pages`' nodes and edges.
///
/// One row per producing document, for the WebSite node as much as for the
/// WebPage: two URL documents on one domain share a single physical WebSite
/// node, so a single row would let deleting the first take a node the second
/// still references — the merged-entity rule applied to a second artifact
/// class. Every candidate edge is claimed, including the ones the `has_edges`
/// filter keeps the graph write from re-issuing: an edge an earlier run
/// already created is still produced by this document, and a surplus claimant
/// only ever *prevents* a deletion.
///
/// These artifacts had no ownership row at all once — they are
/// `add_nodes_raw` JSON blobs rather than DataPoints, so [`provenance_rows`]
/// never saw them — which also made them survive every delete.
pub(crate) fn web_page_ownership_rows(
    id: LedgerIdentity,
    pages: &[WebPage],
) -> (
    Vec<cognee_database::GraphNode>,
    Vec<cognee_database::GraphEdge>,
) {
    let mut nodes = Vec::new();
    let mut edges = Vec::new();
    for page in pages {
        nodes.push(web_page_provenance_row(
            id,
            page.data_id,
            page.page_id,
            "WebPage",
            page.url.clone(),
            &page.page_node,
        ));
        nodes.push(web_page_provenance_row(
            id,
            page.data_id,
            page.site_id,
            "WebSite",
            page.domain.clone(),
            &page.site_node,
        ));
        edges.push(web_page_provenance_edge_row(
            id,
            page.data_id,
            page.page_id,
            "PART_OF",
            page.site_id,
        ));
        for chunk_id in &page.chunk_ids {
            edges.push(web_page_provenance_edge_row(
                id,
                page.data_id,
                *chunk_id,
                "SOURCED_FROM",
                page.page_id,
            ));
        }
    }
    (nodes, edges)
}

/// The graph nodes and candidate edges of `pages`: one node per id (the last
/// document's copy wins, as two documents of one URL or one domain share it)
/// and one edge per `(source, target, relationship)`, first seen first.
pub(crate) fn web_page_graph(pages: &[WebPage]) -> (Vec<serde_json::Value>, Vec<EdgeData>) {
    let mut nodes_by_id: HashMap<String, serde_json::Value> = HashMap::new();
    let mut candidate_edges: Vec<EdgeData> = Vec::new();
    let mut seen_edges: HashSet<(String, String, String)> = HashSet::new();
    for page in pages {
        let page_id = page.page_id.to_string();
        nodes_by_id.insert(page_id.clone(), page.page_node.clone());
        nodes_by_id.insert(page.site_id.to_string(), page.site_node.clone());
        push_unique_edge(
            &mut candidate_edges,
            &mut seen_edges,
            page_id.clone(),
            page.site_id.to_string(),
            "PART_OF",
        );
        for chunk_id in &page.chunk_ids {
            push_unique_edge(
                &mut candidate_edges,
                &mut seen_edges,
                chunk_id.to_string(),
                page_id.clone(),
                "SOURCED_FROM",
            );
        }
    }
    (nodes_by_id.into_values().collect(), candidate_edges)
}

/// Create deterministic WebPage/WebSite graph provenance for URL-sourced
/// documents (standalone).
///
/// [`web_page_artifacts`] followed by the web-page part of the persistence
/// layer: ownership of the nodes and edges is recorded in `db` before any of
/// them reaches the graph (I1), the WebPage / WebSite nodes and the chunk
/// nodes the `SOURCED_FROM` edges start at are written before any edge, and an
/// edge the graph already holds is not written again. The chunks need not be
/// stored beforehand. A chunk the graph already holds is left as stored, not
/// overwritten with the copy passed here, which may lack what an earlier write
/// stored (such as the provenance stamps on the chunks
/// [`extract_graph_from_data`] returns). The cognify pipeline does not call
/// this: its extraction stage carries the artifacts to the persistence step
/// instead.
pub async fn create_web_page_nodes(
    documents: &[Document],
    chunks: &[DocumentChunk],
    graph_db: Arc<dyn GraphDBTrait>,
    db: &dyn RelationalDb,
    id: LedgerIdentity,
) -> Result<(), CognifyError> {
    let artifacts = web_page_artifacts(documents, chunks);
    crate::persist::persist_web_pages(db, graph_db.as_ref(), id, &artifacts, chunks).await
}

fn push_unique_edge(
    edges: &mut Vec<EdgeData>,
    seen: &mut HashSet<(String, String, String)>,
    source: String,
    target: String,
    relationship: &str,
) {
    let key = (source.clone(), target.clone(), relationship.to_string());
    if seen.insert(key) {
        edges.push((source, target, relationship.to_string(), empty_edge_props()));
    }
}

/// One ownership row for a WebPage / WebSite graph node.
///
/// `indexed_fields` is deliberately empty: these nodes go in through
/// `add_nodes_raw` and are never vector-indexed, so an empty field list is what
/// keeps the delete path from issuing vector-point ids that never existed.
fn web_page_provenance_row(
    id: LedgerIdentity,
    data_id: Uuid,
    node_id: Uuid,
    node_type: &str,
    label: String,
    attributes: &serde_json::Value,
) -> cognee_database::GraphNode {
    cognee_database::GraphNode {
        id: provenance_node_id(id.tenant_id, id.user_id, id.dataset_id, data_id, node_id),
        slug: node_id,
        user_id: id.user_id,
        data_id,
        dataset_id: id.dataset_id,
        pipeline_run_id: id.pipeline_run_id,
        label: Some(label),
        node_type: node_type.to_string(),
        indexed_fields: json!([]),
        attributes: Some(attributes.clone()),
        created_at: Utc::now(),
    }
}

/// One ownership row for a PART_OF / SOURCED_FROM graph edge.
fn web_page_provenance_edge_row(
    id: LedgerIdentity,
    data_id: Uuid,
    source_id: Uuid,
    relationship_name: &str,
    target_id: Uuid,
) -> cognee_database::GraphEdge {
    cognee_database::GraphEdge {
        id: provenance_edge_id(
            id.tenant_id,
            id.user_id,
            id.dataset_id,
            data_id,
            source_id,
            relationship_name,
            target_id,
        ),
        slug: triplet_slug(source_id, relationship_name, target_id),
        user_id: id.user_id,
        data_id,
        dataset_id: id.dataset_id,
        pipeline_run_id: id.pipeline_run_id,
        source_node_id: source_id,
        destination_node_id: target_id,
        relationship_name: relationship_name.to_string(),
        label: None,
        attributes: None,
        created_at: Utc::now(),
    }
}

// ---------------------------------------------------------------------------
// Task 3 (custom schema): extract_dynamic_graphs_from_data
// ---------------------------------------------------------------------------

/// Extract custom DataPoint graphs from chunks using a runtime JSON Schema.
///
/// The custom-model branch of Python's `extract_graph_from_data`: one
/// `extract_content_graph` call per chunk, with the same prompt the default
/// path sends (the default graph prompt with the chunk's temporal hints, or
/// the custom prompt verbatim). Python creates Pydantic classes at runtime; Rust compiles the same schema
/// boundary into [`DynamicGraphSchema`] and asks the object-safe LLM API for a
/// raw structured value. Persistence is deliberately a later step so the
/// fused extraction/summarization task retains its current ownership boundary.
pub async fn extract_dynamic_graphs_from_data(
    input: &ExtractedChunks,
    llm: Arc<dyn Llm>,
    config: &CognifyConfig,
) -> Result<DynamicExtractionData, CognifyError> {
    let schema_value = config.graph_schema.as_ref().ok_or_else(|| {
        CognifyError::ConfigError(
            "runtime custom graph extraction requires CognifyConfig.graph_schema".to_string(),
        )
    })?;
    let schema = Arc::new(
        DynamicGraphSchema::compile(schema_value)
            .map_err(|error| CognifyError::ConfigError(error.to_string()))?,
    );
    let extractable: Vec<&DocumentChunk> = input
        .chunks
        .iter()
        .filter(|chunk| !chunk.is_dlt_row())
        .collect();
    // Date hints for the default prompt, computed per document over the whole
    // extraction set exactly as `extract_graph_from_data` does: Python's
    // `extract_content_graph` renders them into the default prompt whatever
    // the response model, and sends a custom prompt verbatim with none.
    let mut temporal_hints = if config.custom_extraction_prompt.is_none() {
        chunk_temporal_hints(extractable.iter().copied())
    } else {
        HashMap::new()
    };
    if extractable.is_empty() {
        return Ok(DynamicExtractionData {
            graphs: Vec::new(),
            failures: input.failures.clone(),
            excluded_items: HashSet::new(),
        });
    }

    let failure_policy = config.failure_policy();
    let fail_fast = failure_policy.stop == FailureStop::FailFast;
    let max_parallel = config.max_parallel_extractions.max(1);
    let custom_prompt = config.custom_extraction_prompt.clone();
    let dataset_id = input.dataset_id;
    let mut failures = input.failures.clone();
    let mut graphs = Vec::new();
    let mut aborted = false;

    // One stream over every chunk, as on the default path: at most
    // `max_parallel` calls in flight, no batch boundary, inputs built when a
    // call is about to start, outcomes returned in chunk order.
    let outcomes = dispatch_chunk_calls(
        extractable.len(),
        max_parallel,
        fail_fast,
        "custom graph extraction",
        |index| {
            let chunk = extractable[index];
            let hints = temporal_hints.remove(&chunk.base.id).unwrap_or_default();
            dynamic_graph_call(
                &llm,
                &schema,
                custom_prompt.as_deref(),
                dataset_id,
                &chunk.text,
                &hints,
            )
        },
        // Each call is spawned like the other extractors': CPU-bound
        // validation spreads across the runtime, and a panicking chunk becomes
        // that chunk's failure under the policy instead of unwinding the stage.
        dynamic_task_error,
    )
    .await;

    // Failures first, then the undispatched chunks, as on the default path.
    let mut skipped: Vec<Uuid> = Vec::new();
    for (chunk, outcome) in extractable.iter().zip(outcomes) {
        let (chunk_id, data_id) = (chunk.base.id, chunk.document_id);
        match outcome {
            ChunkCall::Done(Ok(graph)) => graphs.push(AttributedDynamicGraph {
                graph,
                chunk_id,
                data_id,
            }),
            ChunkCall::Done(Err(error)) => {
                warn!(%data_id, %chunk_id, "dynamic graph extraction failed: {error}");
                failures.record_error(
                    StageFailure {
                        stage: FailureStage::GraphExtraction,
                        data_id,
                        chunk_id: Some(chunk_id),
                        error: error.to_string(),
                        fails_item: true,
                    },
                    &error,
                );
                aborted |= fail_fast;
            }
            ChunkCall::Skipped => skipped.push(data_id),
        }
    }
    for data_id in skipped {
        failures.mark_unreached(data_id);
    }

    if aborted && failure_policy.scope != RollbackScope::FailedItems {
        return Err(CognifyError::RunFailed {
            report: Box::new(failures),
        });
    }
    let excluded_items: HashSet<Uuid> = if aborted {
        failures
            .failed_items()
            .iter()
            .chain(failures.unreached_items().iter())
            .copied()
            .collect()
    } else {
        HashSet::new()
    };
    graphs.retain(|graph| !excluded_items.contains(&graph.data_id));

    Ok(DynamicExtractionData {
        graphs,
        failures,
        excluded_items,
    })
}

/// Turn runtime-schema extraction output into the stage's
/// [`ExtractedGraphData`]: keep only complete files after a `FailFast` abort,
/// the same all-or-nothing partition the other extraction paths apply, and
/// point each chunk's `contains` at its graph per `attachment` (omitted is
/// [`ChunkAttachment::Direct`], as in Python).
pub(crate) fn attach_dynamic_graphs(
    input: &ExtractedChunks,
    extracted: DynamicExtractionData,
    attachment: Option<ChunkAttachment>,
) -> ExtractedGraphData {
    let excluded = &extracted.excluded_items;
    let mut chunks: Vec<DocumentChunk> = input
        .chunks
        .iter()
        .filter(|chunk| !excluded.contains(&chunk.document_id))
        .cloned()
        .collect();
    let attachment = attachment.unwrap_or(ChunkAttachment::Direct);
    for attributed in &extracted.graphs {
        let targets = match attachment {
            ChunkAttachment::Direct => attributed.graph.direct_attachment_targets(),
            ChunkAttachment::All => attributed.graph.all_attachment_targets(),
        };
        if let Some(chunk) = chunks
            .iter_mut()
            .find(|chunk| chunk.base.id == attributed.chunk_id)
        {
            chunk.contains = targets
                .into_iter()
                .map(|target| json!(target.to_string()))
                .collect();
        }
    }
    ExtractedGraphData {
        chunks,
        documents: input
            .documents
            .iter()
            .filter(|document| !excluded.contains(&document.base.id))
            .cloned()
            .collect(),
        entities: vec![],
        timestamps: vec![],
        edges: vec![],
        claimed_existing_edges: vec![],
        handoff: PersistHandoff::default(),
        producers: ArtifactProducers::default(),
        dynamic_graphs: extracted.graphs,
        backend_summaries: vec![],
        dataset_id: input.dataset_id,
        user_id: input.user_id,
        tenant_id: input.tenant_id,
        failures: extracted.failures,
    }
}

// ---------------------------------------------------------------------------
// Task 3b: summarize_text — the other half of the fused stage; runs
// concurrently with `extract_graph_from_data` over the same chunks.
// ---------------------------------------------------------------------------

/// Summarize text chunks via LLM (the second half of task 3).
///
/// If summarization is enabled in config, generates summaries for each chunk
/// using batched parallel LLM calls.
///
/// Honours axis 1: under [`FailureStop::FailFast`], and only when a
/// summarization failure would actually fail its item (see
/// `tolerate_summarization_failures`), the first failed chunk stops further
/// calls from being *dispatched*. Nothing already in flight is cancelled and no
/// finished summary is discarded, so the granularity is the in-flight window —
/// up to `max_parallel_extractions` calls are already outstanding when the
/// first failure returns. The files whose chunks went undispatched are marked
/// unreached, which keeps them out of the completion markers and inside the
/// item-scoped sweep.
///
/// # Delegation to a summarizing graph backend
///
/// When `config.graph_backend` reports
/// [`ChunkGraphExtractor::summarizes_chunks`] and
/// [`CognifyConfig::enable_summarization`] is on, this function returns **no
/// summaries and makes no LLM call**: the backend produces each chunk's summary
/// from that chunk's own graph, inside
/// [`extract_graph_from_data`], and they arrive
/// as [`ExtractedGraphData::backend_summaries`].
///
/// That makes the run's *extraction* stage a precondition of this one, not an
/// option. The rule is: **a run that sets `graph_backend` must be a run whose
/// extraction stage uses it.** `config.graph_backend` means "this run's
/// extraction stage is the backend", and it is read nowhere else. Configure a
/// summarizing backend on a pipeline that never calls
/// [`extract_graph_from_data`] and the summaries are not moved, they are gone —
/// this branch stands down and nothing takes over. `make_summarize_text_task`
/// therefore documents the two pairings it supports, and no others.
pub async fn summarize_text(
    input: &ExtractedChunks,
    llm: Arc<dyn Llm>,
    config: &CognifyConfig,
) -> Result<SummarizedChunks, CognifyError> {
    // Filter out DLT chunks — structured data rows should not be summarized.
    // Mirrors Python: cognee/tasks/summarization/summarize_text.py:52-62
    let non_dlt_chunks: Vec<DocumentChunk> = input
        .chunks
        .iter()
        .filter(|c| !c.is_dlt_row())
        .cloned()
        .collect();

    if non_dlt_chunks.len() < input.chunks.len() {
        info!(
            "Skipping {} DLT chunks from summarization ({} non-DLT chunks remain)",
            input.chunks.len() - non_dlt_chunks.len(),
            non_dlt_chunks.len()
        );
    }

    // A graph backend that summarizes takes over this stage entirely: it
    // produces each summary from that chunk's own extracted graph, inside the
    // sibling extraction branch (see `ExtractedGraphData::backend_summaries`).
    // Returning here is what makes the LLM-free path actually LLM-free — not
    // one structured-output call is issued. The decision is per run, not per
    // chunk, because this branch runs concurrently with extraction and cannot
    // learn which chunks the backend declined.
    //
    // The precondition — and it is a precondition, not an assumption this
    // branch can check — is that the run's extraction stage is the one driving
    // this same backend. `config.graph_backend` is read by
    // `extract_graph_from_data` and nowhere else, so a pipeline that sets it
    // without running that stage loses every summary here with nothing
    // producing a replacement. The rustdoc on this function and on
    // `make_summarize_text_task` state the supported pairings; do not widen
    // them without giving this branch a way to know its sibling.
    //
    // `enable_summarization` is read first, and the extraction branch reads it
    // too (`extract_graphs_via_backend`): with the flag off neither seam
    // summarizes, so the run falls through to the "Summarization disabled in
    // config" path below and produces no summaries from either source.
    //
    // ⚠️ A pure `Ok`, deliberately: under the `try_parallel` in
    // `make_extract_graph_and_summarize_task_with_rank` an `Err` from this
    // branch drops the sibling mid-write. Never turn this into a `?`.
    if config.enable_summarization
        && config
            .graph_backend
            .as_ref()
            .is_some_and(|backend| backend.0.summarizes_chunks())
    {
        info!(
            backend = config
                .graph_backend
                .as_ref()
                .map_or("<none>", |backend| backend.0.name()),
            chunks = non_dlt_chunks.len(),
            "Summarization delegated to the graph backend; skipping the LLM summarizer. \
             The extraction stage must be running this same backend, or these chunks get \
             no summary from anywhere"
        );
        return Ok(SummarizedChunks {
            summaries: Vec::new(),
            failures: FailureReport::with_policy(&config.failure_policy()),
        });
    }

    let failure_policy = config.failure_policy();
    // Deliberately **not** seeded from `input.failures`: this stage now runs
    // concurrently with graph extraction, which carries the upstream report
    // forward itself. Seeding here would put every upstream entry on both sides
    // of the [`FailureReport::absorb`] that merges them. The policy is still
    // read so the branch pushes under the run's configured entry cap.
    let mut failures = FailureReport::with_policy(&failure_policy);

    let summaries = if config.enable_summarization && !non_dlt_chunks.is_empty() {
        // Axis 1 reaches this stage here. `FailFast` alone is not enough: with
        // `tolerate_summarization_failures` on, a failed summary fails nothing,
        // so there is no failure for the axis to stop on and the run must keep
        // summarizing. The flag is the conjunction of the two.
        let stop_on_failure =
            failure_policy.stop == FailureStop::FailFast && !config.tolerate_summarization_failures;
        let summary_extractor =
            SummaryExtractor::new_with_schema(llm, config.summary_schema.clone())
                .with_max_parallel(config.max_parallel_extractions)
                .with_fail_fast(stop_on_failure);

        // Stream every chunk through one bounded pipeline. `summarize_chunks`
        // already caps in-flight requests at `max_parallel_extractions` internally
        // (issue #19), so an outer batch loop would only insert a sequential
        // barrier between batches without lowering peak concurrency.
        //
        // The stream is drained whatever happens: a failing chunk is data, not
        // a reason to abandon the summaries already paid for, and no in-flight
        // call is ever cancelled. Under `stop_on_failure` what stops is
        // *dispatch* — chunks not yet admitted come back in `outcome.skipped`
        // instead of being paid for to produce a result the run is about to
        // sweep. Whether the failure ends the run is still decided at the end
        // of the run, not here.
        let outcome = summary_extractor
            .summarize_chunks(&non_dlt_chunks, None)
            .await;

        if !outcome.failures.is_empty() || !outcome.skipped.is_empty() {
            let chunk_documents: HashMap<Uuid, Uuid> = non_dlt_chunks
                .iter()
                .map(|c| (c.base.id, c.document_id))
                .collect();
            // A nil `data_id` here would be inserted into the report's
            // failed-item set — the exact set the sweep selects by — so the
            // impossible case is made loud rather than silent.
            #[allow(clippy::expect_used, reason = "invariant is upheld by construction")]
            let data_id_of = |chunk_id: &Uuid| -> Uuid {
                chunk_documents.get(chunk_id).copied().expect(
                    "chunk_documents is built from the same slice that was summarized, \
                     so every returned chunk_id is present",
                )
            };
            for (chunk_id, error) in &outcome.failures {
                let data_id = data_id_of(chunk_id);
                warn!(
                    data_id = %data_id,
                    chunk_id = %chunk_id,
                    "summarization failed for chunk: {error}"
                );
                // `fails_item` is the entire meaning of the config flag: with
                // tolerance on the failure is still listed and still counted in
                // the total, but it stays out of `failed_items`, out of the
                // chunk-failure ratio, and out of every fatality decision.
                failures.record_error(
                    StageFailure {
                        stage: FailureStage::Summarization,
                        data_id,
                        chunk_id: Some(*chunk_id),
                        error: error.to_string(),
                        fails_item: !config.tolerate_summarization_failures,
                    },
                    error,
                );
            }
            // A file whose summaries were never dispatched has not been fully
            // processed, so it must not end the run marked complete. This is
            // the same `mark_unreached` the extraction stages use for the
            // chunks after a `FailFast` abort, and it is what keeps a stopped
            // summarization from silently producing summary-less files under
            // `FailedItems`. `mark_unreached` is a no-op for a file already in
            // `failed_items`, so a file that both failed and was cut short
            // stays a failure.
            for chunk_id in &outcome.skipped {
                failures.mark_unreached(data_id_of(chunk_id));
            }
            if !outcome.skipped.is_empty() {
                warn!(
                    skipped_chunks = outcome.skipped.len(),
                    "summarization stopped early under FailFast; the remaining chunks were \
                     never dispatched"
                );
            }
        }

        info!("Generated {} summaries", outcome.summaries.len());
        outcome.summaries
    } else {
        if !config.enable_summarization {
            info!("Summarization disabled in config");
        } else {
            info!("No non-DLT chunks to summarize");
        }
        Vec::new()
    };

    // This stage does not decide which chunks and documents survive — since the
    // re-typing it does not carry them at all. The sibling extraction branch
    // owns them, and it is also the branch that commits those files' entities
    // and edges to the graph, so it is the only one that can drop a file
    // without manufacturing the partial-file shape invariant I2 exists to
    // prevent. What used to hold because this stage ran *after* extraction now
    // holds because the merge in [`make_extract_graph_and_summarize_task`]
    // applies extraction's exclusions to the summaries. A summarization failure
    // is still only recorded here; the sweep is what removes the item.
    Ok(SummarizedChunks {
        summaries,
        failures,
    })
}

// ---------------------------------------------------------------------------
// Task 5: add_data_points
// ---------------------------------------------------------------------------

/// Write everything the run produced: the persistence step (Task 5).
///
/// Every graph, vector, ledger and edge-evidence write of the cognify run
/// happens here, through the persistence layer ([`crate::persist`]): the
/// extracted entities, Timestamps and semantic edges, the claimed existing
/// edges' ownership rows, the WebPage / WebSite artifacts, the chunks,
/// summaries, entity types and documents, the runtime custom graphs, the
/// structural edges, the vector points (no triplets: Python stopped embedding
/// them in SDK-1115, and so did Rust, SDK-1039) and the edge evidence.
///
/// The run is persisted as **one group** today. The layer writes the ledger
/// rows *before* the first graph or vector write, mirroring Python's
/// `add_data_points.py:138-141` ("the rollback ledger is written BEFORE the
/// graph/vector writes so a failed write can always be swept"). Python's
/// `if user and dataset and data:` guard has no Rust counterpart any more: the
/// database is non-optional and an absent `user_id` resolves to
/// [`DEFAULT_LEDGER_USER_ID`], so the ledger is always written.
pub async fn add_data_points(
    input: &SummarizedData,
    graph_db: Arc<dyn GraphDBTrait>,
    vector_db: Arc<dyn VectorDB>,
    embedding_engine: Arc<dyn EmbeddingEngine>,
    db: &dyn RelationalDb,
    // The run whose ownership rows these artifacts get. `None` when the stage
    // is driven outside a pipeline executor.
    pipeline_run_id: Option<Uuid>,
    config: &CognifyConfig,
) -> Result<CognifyResult, CognifyError> {
    let ledger = LedgerIdentity::new(
        input.tenant_id,
        input.user_id,
        input.dataset_id,
        pipeline_run_id,
    );
    // A run with no user records no evidence: Python's buffer skips a context
    // without a user (`ProvenanceBuffer.capture`, `buffer.py:105`), where the
    // ownership ledger falls back to the default user. A host that records the
    // run under its own id (the HTTP server's dispatcher) keys the evidence on
    // that id, so the lookup's COMPLETED filter sees it; ownership stays on the
    // executor's run id.
    let evidence_identity = LedgerIdentity {
        pipeline_run_id: config.evidence_pipeline_run_id.or(ledger.pipeline_run_id),
        ..ledger
    };
    let evidence =
        (config.edge_evidence_enabled && input.user_id.is_some()).then_some(evidence_identity);
    let context = crate::persist::PersistContext {
        graph_db: &graph_db,
        vector_db: &vector_db,
        embedding_engine: &embedding_engine,
        db,
        ledger,
        evidence,
        user_id: input.user_id,
        config,
        run_chunk_documents: None,
        index_edge_types: true,
    };
    let group = crate::persist::PersistGroup {
        chunks: &input.chunks,
        documents: &input.documents,
        summaries: &input.summaries,
        entities: &input.entities,
        timestamps: &input.timestamps,
        edges: &input.edges,
        claimed_existing_edges: &input.claimed_existing_edges,
        producers: &input.producers,
        dynamic_graphs: &input.dynamic_graphs,
        web_pages: &input.handoff.web_pages,
        dlt: None,
    };
    let mut state = crate::persist::PersistState::default();
    crate::persist::persist_group(group, &mut state, &context).await?;
    let written = state.into_outputs();

    Ok(CognifyResult {
        chunks: input.chunks.clone(),
        entities: input.entities.clone(),
        edges: input.edges.clone(),
        summaries: input.summaries.clone(),
        edge_types: written.edge_types,
        embeddings: written.embeddings,
        embedding_count: written.embedding_count,
        indexed_fields: written.indexed_fields,
        documents_for_dlt: input.documents.clone(),
        already_completed: false,
        prior_pipeline_run_id: None,
        pipeline_run_id,
        // Forwarded verbatim: this stage collects nothing of its own — every
        // failure it could hit is a persistence failure, which is run-fatal
        // under every configuration and propagates as its own error variant.
        failures: input.failures.clone(),
        // Filled by `cognify()` once the run has ended.
        items: vec![],
    })
}

/// The edge-evidence rows of one persisted group: which chunks support which
/// graph edges (`provenance_edge_evidence`).
///
/// Port of Python's `capture_graph_provenance`
/// (`modules/provenance/edge_evidence/capture.py`); the rows are built by
/// [`crate::edge_evidence::build_edge_evidence`].
pub(crate) fn edge_evidence_rows<'a>(
    id: LedgerIdentity,
    chunks: &[DocumentChunk],
    structural_edges: impl IntoIterator<Item = &'a EdgeData>,
    producers: &ArtifactProducers,
) -> Vec<cognee_database::EdgeEvidence> {
    let scope = crate::edge_evidence::EvidenceScope {
        tenant_id: id.tenant_id,
        user_id: id.user_id,
        dataset_id: id.dataset_id,
        pipeline_run_id: id.pipeline_run_id,
        captured_at: Utc::now(),
    };
    crate::edge_evidence::build_edge_evidence(&scope, chunks, structural_edges, producers)
}

/// Vector-index runtime custom DataPoints inside a bulk-load scope of their own handled exactly like
/// [`index_data_points_except`]': a store that rejects the hint is written without
/// it, and the scope is finished on success and failure alike.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn index_dynamic_graph(
    nodes: &[&DynamicDataPoint],
    dataset_id: Uuid,
    engine: Arc<dyn EmbeddingEngine>,
    vector_db: Arc<dyn VectorDB>,
    config: &CognifyConfig,
    stats: &mut IndexedFieldsStats,
) -> Result<Vec<Embedding>, CognifyError> {
    let bulk = match BulkLoadGuard::begin(vector_db.as_ref()).await {
        Ok(guard) => Some(guard),
        Err(e) => {
            warn!(error = %e, "index_dynamic_graph: vector store rejected the bulk-load scope");
            None
        }
    };
    let indexed =
        index_dynamic_graph_points(nodes, dataset_id, &engine, &vector_db, config, stats).await;
    if let Some(bulk) = bulk
        && let Err(e) = bulk.finish().await
    {
        warn!(error = %e, "index_dynamic_graph: vector store failed to finish its bulk load");
    }
    indexed
}

/// The body of [`index_dynamic_graph`]: one `{type}_{field}` collection per
/// declared index field (Python `index_data_points`).
#[allow(clippy::too_many_arguments)]
async fn index_dynamic_graph_points(
    nodes: &[&DynamicDataPoint],
    dataset_id: Uuid,
    engine: &Arc<dyn EmbeddingEngine>,
    vector_db: &Arc<dyn VectorDB>,
    config: &CognifyConfig,
    stats: &mut IndexedFieldsStats,
) -> Result<Vec<Embedding>, CognifyError> {
    let window = cognee_vector::write_window_points(engine.dimension());
    let mut collections: BTreeMap<(&str, &str), Vec<(&DynamicDataPoint, String)>> = BTreeMap::new();
    for &node in nodes {
        for (field, text) in node.index_field_texts() {
            collections
                .entry((node.base.data_type.as_str(), field))
                .or_default()
                .push((node, text));
        }
    }

    let mut retained = Vec::new();
    for ((data_type, field), entries) in collections {
        if !vector_db
            .has_collection(data_type, field)
            .await
            .map_err(|error| CognifyError::VectorDBError(error.to_string()))?
        {
            vector_db
                .create_collection(data_type, field, engine.dimension())
                .await
                .map_err(|error| CognifyError::VectorDBError(error.to_string()))?;
        }
        announce_index_write(vector_db, data_type, field, entries.len()).await?;
        for window_entries in entries.chunks(window) {
            let texts: Vec<&str> = window_entries
                .iter()
                .map(|(_, text)| text.as_str())
                .collect();
            let vectors = cognee_embedding::embed_in_batches(engine.as_ref(), &texts)
                .await
                .map_err(|error| CognifyError::EmbeddingError(error.to_string()))?;
            let points: Vec<VectorPoint> = window_entries
                .iter()
                .zip(vectors)
                .map(|((node, text), vector)| {
                    if config.retain_embeddings {
                        retained.push(Embedding::new(
                            node.base.id,
                            data_type.to_string(),
                            field.to_string(),
                            vector.clone(),
                        ));
                    }
                    // Python's `IndexSchema` row: the custom model's own
                    // properties stay on the graph node, never in the payload,
                    // except the reference scalars `getattr` would find.
                    let metadata = index_schema_payload(
                        &node.base,
                        text.clone(),
                        &dynamic_index_refs(&node.properties),
                        Some(dataset_id),
                    );
                    VectorPoint {
                        id: node.base.id,
                        vector,
                        metadata,
                    }
                })
                .collect();
            vector_db
                .index_points(data_type, field, &points)
                .await
                .map_err(|error| CognifyError::VectorDBError(error.to_string()))?;
        }
        stats.record(data_type, field, entries.len());
    }

    Ok(retained)
}

/// Resolve the retrieval text for an edge, mirroring Python's
/// `get_edge_retrieval_text(edge_text, relationship_name)`
/// (prepare_edges_for_storage.py:26-28 via index_graph_edges.py:33-53):
/// prefer the nonblank `edge_text` property, fall back to the nonblank
/// `relationship_name`, else return an empty string (caller drops empties).
/// Stamp the default `edge_text` on extracted edges that have none — an LLM
/// edge with a blank description, or an ontology edge (Python
/// `ensure_default_edge_properties` over the same edges).
fn stamp_extracted_edge_text(
    dedup_result: &mut crate::graph_integration::DeduplicationResult,
    timestamps: &[TimestampNode],
) {
    use crate::graph_extraction::{EdgeLabels, ensure_default_edge_text_for_pairs};

    let mut labels = EdgeLabels::default();
    for node in timestamps {
        labels.insert(node.timestamp.base.id, &node.timestamp.name);
    }
    for pair in &dedup_result.unique_nodes {
        labels.insert(pair.entity.base.id, &pair.entity.name);
        for entity_type in pair.entity_types() {
            labels.insert(entity_type.base.id, &entity_type.name);
        }
    }
    let unlabelled = ensure_default_edge_text_for_pairs(&mut dedup_result.unique_edges, &labels);
    if unlabelled > 0 {
        debug!(
            unlabelled,
            "Extracted edges left without edge_text: an endpoint is not in this batch"
        );
    }
}

/// Give each structural edge the `edge_text` Python's `add_data_points` does:
/// `"Document chunk mentions {name}: {description}"` on a chunk→entity
/// `contains` edge whose entity has a description, else the generic
/// `"{source} {relationship} {target}."` (see
/// [`crate::graph_extraction::ensure_default_edge_text`]).
///
/// Python takes the description from the chunk's own extraction of the
/// entity; Rust has one deduplicated `Entity` per id by this stage, so every
/// chunk's `contains` edge to it carries that entity's description.
///
/// Runtime custom DataPoints are labelled with Python's `_get_node_label`
/// rule ([`DynamicDataPoint::label`]), so a chunk's `contains` edge to one and
/// each custom field edge get the generic sentence too — Python attaches
/// custom nodes without the `"Document chunk mentions"` text.
pub(crate) fn stamp_structural_edge_text(
    structural_edges: &mut [EdgeData],
    dynamic_edges: &mut [EdgeData],
    input: &crate::persist::PersistGroup<'_>,
    dynamic_nodes: &BTreeMap<Uuid, &DynamicDataPoint>,
) {
    use crate::graph_extraction::{EdgeLabels, chunk_mentions_text, ensure_default_edge_text};

    let mut labels = EdgeLabels::default();
    for (id, node) in dynamic_nodes {
        labels.insert_label(*id, node.label());
    }
    for chunk in input.chunks {
        labels.insert(chunk.base.id, &chunk.text);
    }
    for summary in input.summaries {
        labels.insert(summary.base.id, &summary.text);
    }
    for document in input.documents {
        labels.insert(document.base.id, &document.name);
    }
    let mut mentions: HashMap<String, String> = HashMap::new();
    for pair in input.entities {
        labels.insert(pair.entity.base.id, &pair.entity.name);
        for entity_type in pair.entity_types() {
            labels.insert(entity_type.base.id, &entity_type.name);
        }
        if let Some(text) = chunk_mentions_text(&pair.entity.name, &pair.entity.description) {
            mentions.insert(pair.entity.base.id.to_string(), text);
        }
    }
    for node in input.timestamps {
        let timestamp = &node.timestamp;
        labels.insert(timestamp.base.id, &timestamp.name);
        if let Some(text) = chunk_mentions_text(&timestamp.name, &node.description) {
            mentions.insert(timestamp.base.id.to_string(), text);
        }
    }

    for (_, target_id, relationship, properties) in structural_edges.iter_mut() {
        if relationship == "contains"
            && let Some(text) = mentions.get(target_id.as_str())
        {
            properties.insert(
                Cow::Borrowed("edge_text"),
                serde_json::Value::String(text.clone()),
            );
        }
    }
    let unlabelled = ensure_default_edge_text(structural_edges, &labels)
        + ensure_default_edge_text(dynamic_edges, &labels);
    if unlabelled > 0 {
        debug!(
            unlabelled,
            "Structural edges left without edge_text: an endpoint is not in this batch"
        );
    }
}

pub(crate) fn edge_retrieval_text(edge_pair: &GraphEdgePair) -> String {
    EdgeType::retrieval_text(
        edge_pair.properties.get("edge_text").map(String::as_str),
        &edge_pair.relationship_name,
    )
}

/// Fold a run's edge retrieval texts into one [`EdgeType`] DataPoint per
/// **derived point id**, summing the counts of every text that collapses onto
/// that id (port of Python's `create_edge_type_datapoints`, SDK-778).
///
/// Counting by raw text alone is not enough. `EdgeType::deterministic_id` runs
/// the text through `normalize_identifier` (lower-case, spaces→underscores,
/// apostrophes stripped), and nothing upstream normalises the LLM's
/// `relationship_name` before it reaches the graph
/// (`graph_integration/expansion.rs` stores the raw string). One cognify run
/// spans many chunks, so `"is a"`, `"Is A"` and `"is_a"` routinely arrive from
/// different chunks of the same document and produce **three** DataPoints
/// carrying **one** id, all handed to a single `index_points` batch:
///
/// * pgvector writes a batch as one multi-row `INSERT … ON CONFLICT (id) DO
///   UPDATE`, which Postgres rejects outright when a row repeats (SQLSTATE
///   21000, "ON CONFLICT DO UPDATE command cannot affect row a second time").
///   That aborted the whole upsert and, upstream, rolled the run's graph writes
///   back.
/// * Since the adapter-side fold landed (#256) nothing errors, but only one
///   occurrence survives on every backend and `number_of_edges` then holds just
///   that one spelling's share of the count instead of the total. (The vector
///   payload no longer stores the count since SDK-1039; the `EdgeType` still
///   carries it, as Python's does.)
///
/// So the fold happens here, at the producer, where the counts are still
/// available to add up. This mirrors the `first_seen` collapse in
/// [`crate::edge_reindex`] — the other writer of
/// `EdgeType_relationship_name` — deliberately: the backfill tool repairs rows
/// this writer failed to write, so the two must agree on both the surviving
/// text and the count, or a repair would silently rewrite a row to a different
/// value than cognify produced.
///
/// Determinism: counts accumulate in a `BTreeMap`, so the texts are folded in
/// lexicographic order and the surviving `relationship_name` is the
/// lexicographically smallest spelling — never `HashMap` iteration order, which
/// would let the persisted name and the embedded vector vary from run to run
/// over identical input.
///
/// Divergence from Python, stated deliberately: Python's
/// `create_edge_type_datapoints` (`index_graph_edges.py`) counts with
/// `Counter(edge_texts)` keyed on the raw text and has the same collision;
/// whichever spelling its adapter-side `deduped_by_id` loop happens to overwrite
/// last is the count that persists. `number_of_edges` is write-only in both
/// SDKs (no retriever, scorer or search path reads it), so summing costs no
/// observable parity, while matching Python would put this writer at odds with
/// `edge_reindex`. See the PR for the full argument.
pub(crate) fn build_edge_types<I>(texts: I, dataset_id: Uuid) -> Vec<EdgeType>
where
    I: IntoIterator<Item = String>,
{
    EdgeType::fold_texts(texts, Some(dataset_id))
}

/// Id of the single `DltRow` chunk a DLT document produces.
///
/// Deterministic in the document's id, so the teardown
/// ([`extract_dlt_fk_edges`]) can name a row's chunk node — the source of its
/// `is_row_of`, foreign-key and column-value edges — without the chunks.
pub fn dlt_row_chunk_id(document_id: Uuid) -> Uuid {
    Uuid::new_v5(&NAMESPACE_OID, format!("{document_id}-0").as_bytes())
}

/// Python's `DltRow.name`: `table:primary_key_value`, read from the document's
/// `external_metadata`. A document that names no table falls back to its own
/// name, and one that names no key to the table alone.
fn dlt_row_name(document: &Document) -> String {
    let metadata = document
        .external_metadata
        .as_deref()
        .and_then(|m| serde_json::from_str::<serde_json::Value>(m).ok());
    let field = |key: &str| {
        metadata
            .as_ref()
            .and_then(|m| m.get(key))
            .and_then(|v| match v {
                serde_json::Value::String(s) => Some(s.clone()),
                serde_json::Value::Number(n) => Some(n.to_string()),
                _ => None,
            })
            .filter(|v| !v.is_empty())
    };
    match (field("table_name"), field("primary_key_value")) {
        (Some(table), Some(key)) => format!("{table}:{key}"),
        (Some(table), None) => table,
        (None, _) => document.name.clone(),
    }
}

// ---------------------------------------------------------------------------
// Task 6: extract_dlt_fk_edges
// ---------------------------------------------------------------------------

/// Create graph edges and schema nodes from DLT-sourced relational data.
///
/// Mirrors the Python `cognee/tasks/ingestion/extract_dlt_fk_edges.py`.
/// This task runs after `add_data_points` in the cognify pipeline. It:
/// 1. Identifies DLT documents from the classified documents list
/// 2. Parses `external_metadata` for table info, foreign key definitions and
///    the optional `column_values` (column -> cell value) of the row
/// 3. Creates `is_row_of` edges from each row's [`DltRow`](cognee_models::DLT_ROW_TYPE)
///    chunk node (see [`dlt_row_chunk_id`]) to its source `SchemaTable`
/// 4. Creates FK-based edges between the chunk nodes of related rows, and
///    column-named edges from a row to the shared `DltColumn` node of each of
///    its cell values
/// 5. Embeds the schema nodes into `SchemaTable_{name,description}`,
///    `SchemaRelationship_{name,description}` and `DltColumn_properties`, the
///    collections Python's `index_data_points` writes and the hybrid entity
///    lane reads
///
/// `chunks` are the run's chunks: only a row that produced a `DltRow` chunk (an
/// empty row produces none) has a node to hang edges on, so only such rows get
/// row-level edges, and a foreign key to a row that is neither produced here nor
/// already in the graph is dropped rather than left dangling.
///
/// If no DLT documents are present, this is a no-op.
///
/// Ownership of the schema nodes and FK edges is recorded in `db` before any of
/// them reaches the graph (I1). The teardown deliberately stays outside the
/// executor — the `pipeline_runs` row is already COMPLETED by the time it runs
/// — but its artifacts still need to be *reachable* by a sweep, so they are
/// stamped with the run id like everything else the run wrote.
#[allow(clippy::too_many_arguments)]
pub async fn extract_dlt_fk_edges(
    documents: &[Document],
    chunks: &[DocumentChunk],
    graph_db: Arc<dyn GraphDBTrait>,
    vector_db: Arc<dyn VectorDB>,
    embedding_engine: Arc<dyn EmbeddingEngine>,
    db: &dyn RelationalDb,
    id: LedgerIdentity,
    // The run's config, for the persistence layer (it reads none of the
    // settings a DLT group could use today, but a run's own config is what
    // every other group is written with).
    config: &CognifyConfig,
) -> Result<(), CognifyError> {
    // Collect DLT documents
    let dlt_docs: Vec<&Document> = documents
        .iter()
        .filter(|d| d.document_type == "dlt_row")
        .collect();

    if dlt_docs.is_empty() {
        return Ok(());
    }

    info!(
        "Processing {} DLT documents for FK edge extraction",
        dlt_docs.len()
    );

    // Parse external_metadata for each DLT document
    // Collect table info and FK definitions
    let mut tables_seen: HashMap<String, DltTableMeta> = HashMap::new();
    let mut dlt_doc_meta: HashMap<Uuid, serde_json::Value> = HashMap::new();
    let mut fk_defs_seen: HashSet<(String, String, String, String)> = HashSet::new();
    // Rows of each table in this batch (Python's `row_count`).
    let mut dlt_row_counts: HashMap<String, i64> = HashMap::new();

    for doc in &dlt_docs {
        let ext_metadata = match &doc.external_metadata {
            Some(m) => match serde_json::from_str::<serde_json::Value>(m) {
                Ok(v) if v.get("source").and_then(|s| s.as_str()) == Some("dlt") => v,
                _ => continue,
            },
            None => continue,
        };

        dlt_doc_meta.insert(doc.base.id, ext_metadata.clone());

        let table_name = ext_metadata
            .get("table_name")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();

        if !table_name.is_empty() {
            dlt_row_counts
                .entry(table_name.clone())
                .and_modify(|n| *n += 1)
                .or_insert(1);
        }

        if !table_name.is_empty() && !tables_seen.contains_key(&table_name) {
            tables_seen.insert(
                table_name.clone(),
                DltTableMeta {
                    schema_info: ext_metadata.get("schema_info").cloned(),
                    foreign_keys: ext_metadata
                        .get("foreign_keys")
                        .and_then(|v| v.as_array())
                        .cloned()
                        .unwrap_or_default(),
                    dlt_db_name: ext_metadata
                        .get("dlt_db_name")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string(),
                },
            );
        }
    }

    if dlt_doc_meta.is_empty() {
        return Ok(());
    }

    let mut all_edges: Vec<cognee_graph::EdgeData> = Vec::new();

    // Phase 1: Build table node IDs (deterministic via uuid5) and SchemaTable nodes
    let mut table_node_ids: HashMap<String, Uuid> = HashMap::new();
    let mut schema_nodes: Vec<serde_json::Value> = Vec::new();

    for (table_name, table_meta) in &tables_seen {
        let id = Uuid::new_v5(&Uuid::NAMESPACE_OID, format!("dlt:{table_name}").as_bytes());
        table_node_ids.insert(table_name.clone(), id);

        let columns_str = table_meta
            .schema_info
            .as_ref()
            .map(|v| v.to_string())
            .unwrap_or_else(|| "[]".to_string());
        let fk_str =
            serde_json::to_string(&table_meta.foreign_keys).unwrap_or_else(|_| "[]".to_string());

        let row_count = dlt_row_counts.get(table_name).copied().unwrap_or(0);
        let table_node = SchemaTableNode {
            id: id.to_string(),
            name: table_name.clone(),
            columns: columns_str,
            primary_key: None,
            foreign_keys: fk_str,
            sample_rows: "[]".to_string(),
            row_count_estimate: Some(row_count),
            // Python's wording (`dlt_schema_graph.py`), embedded into
            // `SchemaTable_description`.
            description: format!(
                "Relational table '{table_name}'{} with {row_count} rows, loaded through dlt.",
                if table_meta.dlt_db_name.is_empty() {
                    String::new()
                } else {
                    format!(" from {}", table_meta.dlt_db_name)
                }
            ),
            data_type: "SchemaTable".to_string(),
        };
        if let Ok(val) = serde_json::to_value(&table_node) {
            schema_nodes.push(val);
        }
    }

    // Phase 2: Create FK relationship edges between table nodes
    for (table_name, table_meta) in &tables_seen {
        for fk in &table_meta.foreign_keys {
            let fk_col = fk
                .get("column")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let ref_table = fk
                .get("ref_table")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let ref_col = fk
                .get("ref_column")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();

            if fk_col.is_empty() || ref_table.is_empty() {
                continue;
            }

            let fk_key = (
                table_name.clone(),
                fk_col.clone(),
                ref_table.clone(),
                ref_col.clone(),
            );
            if fk_defs_seen.contains(&fk_key) {
                continue;
            }
            fk_defs_seen.insert(fk_key);

            let rel_name = format!("{table_name}:{fk_col}->{ref_table}:{ref_col}");
            let rel_id = Uuid::new_v5(&Uuid::NAMESPACE_OID, format!("dlt:{rel_name}").as_bytes());

            // Create SchemaRelationship node for this FK definition
            let rel_node = SchemaRelationshipNode {
                id: rel_id.to_string(),
                name: rel_name.clone(),
                source_table: table_name.clone(),
                target_table: ref_table.clone(),
                relationship_type: "foreign_key".to_string(),
                source_column: fk_col.clone(),
                target_column: ref_col.clone(),
                description: format!("Foreign key: {table_name}.{fk_col} -> {ref_table}.{ref_col}"),
                data_type: "SchemaRelationship".to_string(),
            };
            if let Ok(val) = serde_json::to_value(&rel_node) {
                schema_nodes.push(val);
            }

            // source_table -> relationship (has_foreign_key)
            if let Some(&source_table_id) = table_node_ids.get(table_name.as_str()) {
                let mut props = HashMap::new();
                props.insert(
                    std::borrow::Cow::Borrowed("source_node_id"),
                    json!(source_table_id.to_string()),
                );
                props.insert(
                    std::borrow::Cow::Borrowed("target_node_id"),
                    json!(rel_id.to_string()),
                );
                props.insert(
                    std::borrow::Cow::Borrowed("relationship_name"),
                    json!("has_foreign_key"),
                );
                all_edges.push((
                    source_table_id.to_string(),
                    rel_id.to_string(),
                    "has_foreign_key".to_string(),
                    props,
                ));
            }

            // relationship -> target_table (references_table)
            if let Some(&target_table_id) = table_node_ids.get(ref_table.as_str()) {
                let mut props = HashMap::new();
                props.insert(
                    std::borrow::Cow::Borrowed("source_node_id"),
                    json!(rel_id.to_string()),
                );
                props.insert(
                    std::borrow::Cow::Borrowed("target_node_id"),
                    json!(target_table_id.to_string()),
                );
                props.insert(
                    std::borrow::Cow::Borrowed("relationship_name"),
                    json!("references_table"),
                );
                all_edges.push((
                    rel_id.to_string(),
                    target_table_id.to_string(),
                    "references_table".to_string(),
                    props,
                ));
            }
        }
    }

    // Phase 3: Create row-level edges. They leave the row's `DltRow` chunk
    // node (Python's DltRow), not its document node.
    let mut seen_row_edges: HashSet<(String, String, String)> = HashSet::new();
    let mut column_value_nodes: BTreeMap<Uuid, serde_json::Value> = BTreeMap::new();
    let mut row_chunk_docs: HashMap<Uuid, Uuid> = HashMap::new();
    // DltColumn node id -> the row documents that reference the value.
    let mut column_value_owners: BTreeMap<Uuid, BTreeSet<Uuid>> = BTreeMap::new();
    let produced: HashSet<Uuid> = chunks
        .iter()
        .filter(|c| c.is_dlt_row())
        .map(|c| c.base.id)
        .collect();
    // Foreign-key targets outside this run's rows: already in the graph or not.
    let mut known_targets: HashMap<Uuid, bool> = HashMap::new();

    for (doc_id, ext_metadata) in &dlt_doc_meta {
        let row_id = dlt_row_chunk_id(*doc_id);
        if !produced.contains(&row_id) {
            continue;
        }
        row_chunk_docs.insert(row_id, *doc_id);
        let table_name = ext_metadata
            .get("table_name")
            .and_then(|v| v.as_str())
            .unwrap_or("");

        // Link the row to its SchemaTable node
        if let Some(&table_node_id) = table_node_ids.get(table_name) {
            let mut props = HashMap::new();
            props.insert(
                std::borrow::Cow::Borrowed("source_node_id"),
                json!(row_id.to_string()),
            );
            props.insert(
                std::borrow::Cow::Borrowed("target_node_id"),
                json!(table_node_id.to_string()),
            );
            props.insert(
                std::borrow::Cow::Borrowed("relationship_name"),
                json!("is_row_of"),
            );
            all_edges.push((
                row_id.to_string(),
                table_node_id.to_string(),
                "is_row_of".to_string(),
                props,
            ));
        }

        // Create FK row-level edges
        let fk_references = ext_metadata
            .get("fk_references")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();

        for fk_ref in &fk_references {
            // The reference names the target's data item; its row node is
            // that document's `DltRow` chunk.
            let Some(target_uuid) = fk_ref
                .get("target_data_id")
                .and_then(|v| v.as_str())
                .and_then(|id| Uuid::parse_str(id).ok())
                .map(dlt_row_chunk_id)
            else {
                continue;
            };
            if !produced.contains(&target_uuid) {
                let known = match known_targets.get(&target_uuid) {
                    Some(known) => *known,
                    None => {
                        let known = graph_db
                            .has_node(&target_uuid.to_string())
                            .await
                            .map_err(CognifyError::from)?;
                        known_targets.insert(target_uuid, known);
                        known
                    }
                };
                if !known {
                    continue;
                }
            }
            let target_id = target_uuid.to_string();

            let relationship_name = fk_ref
                .get("relationship_name")
                .and_then(|v| v.as_str())
                .unwrap_or("references")
                .to_string();

            let edge_key = (
                row_id.to_string(),
                target_id.clone(),
                relationship_name.clone(),
            );
            if seen_row_edges.contains(&edge_key) {
                continue;
            }
            seen_row_edges.insert(edge_key);

            let mut props = HashMap::new();
            props.insert(
                std::borrow::Cow::Borrowed("source_node_id"),
                json!(row_id.to_string()),
            );
            props.insert(
                std::borrow::Cow::Borrowed("target_node_id"),
                json!(target_id.clone()),
            );
            props.insert(
                std::borrow::Cow::Borrowed("relationship_name"),
                json!(relationship_name.clone()),
            );
            props.insert(
                std::borrow::Cow::Borrowed("edge_text"),
                json!(relationship_name.replace('_', " ")),
            );
            props.insert(
                std::borrow::Cow::Borrowed("source_table"),
                json!(table_name),
            );
            props.insert(
                std::borrow::Cow::Borrowed("target_table"),
                json!(
                    fk_ref
                        .get("target_table")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                ),
            );
            props.insert(
                std::borrow::Cow::Borrowed("fk_column"),
                json!(fk_ref.get("column").and_then(|v| v.as_str()).unwrap_or("")),
            );

            all_edges.push((row_id.to_string(), target_id, relationship_name, props));
        }

        // Cell-level nodes: one shared DltColumn node per unique
        // (table, column, value), with an edge named after the column, so rows
        // sharing a value connect through the same node.
        let column_values = ext_metadata
            .get("column_values")
            .and_then(|v| v.as_object())
            .into_iter()
            .flatten();
        for (column, value) in column_values {
            let Some(value) = dlt_cell_text(value) else {
                continue;
            };
            let value_node_id = Uuid::new_v5(
                &Uuid::NAMESPACE_OID,
                format!("dlt:colval:{table_name}:{column}:{value}").as_bytes(),
            );
            column_value_owners
                .entry(value_node_id)
                .or_default()
                .insert(*doc_id);
            column_value_nodes.entry(value_node_id).or_insert_with(|| {
                json!({
                    "id": value_node_id.to_string(),
                    "name": format!("{table_name}:{column}:{value}"),
                    "properties": format!("{column} {value} {table_name}"),
                    "description": format!(
                        "Value '{value}' of column '{column}' in DLT-ingested table '{table_name}'."
                    ),
                    "data_type": "DltColumn",
                })
            });

            let edge_key = (
                row_id.to_string(),
                value_node_id.to_string(),
                column.clone(),
            );
            if !seen_row_edges.insert(edge_key) {
                continue;
            }
            let mut props = HashMap::new();
            props.insert(
                std::borrow::Cow::Borrowed("source_node_id"),
                json!(row_id.to_string()),
            );
            props.insert(
                std::borrow::Cow::Borrowed("target_node_id"),
                json!(value_node_id.to_string()),
            );
            props.insert(
                std::borrow::Cow::Borrowed("relationship_name"),
                json!(column),
            );
            props.insert(
                std::borrow::Cow::Borrowed("edge_text"),
                json!(format!("{column} {value}")),
            );
            props.insert(
                std::borrow::Cow::Borrowed("source_table"),
                json!(table_name),
            );
            props.insert(
                std::borrow::Cow::Borrowed("updated_at"),
                json!(Utc::now().to_rfc3339()),
            );
            all_edges.push((
                row_id.to_string(),
                value_node_id.to_string(),
                column.clone(),
                props,
            ));
        }
    }
    schema_nodes.extend(column_value_nodes.into_values());

    if !all_edges.is_empty() {
        info!(
            "Built {} DLT FK edges ({} tables, {} FK definitions)",
            all_edges.len(),
            table_node_ids.len(),
            fk_defs_seen.len()
        );
    }

    // Everything is written by the persistence layer, as a group of its own:
    // the schema nodes and FK edges are claimed in the ledger before a single
    // one of them reaches the graph (I1), then the schema nodes (SchemaTable,
    // SchemaRelationship and DltColumn) and the edges are written, and the
    // schema nodes embedded as Python's `index_data_points` does. The state is
    // fresh: this step runs after the pipeline, and nothing it writes was
    // written by the run's own group.
    let artifacts = DltArtifacts {
        schema_nodes,
        edges: all_edges,
        row_chunk_docs,
        column_value_owners,
    };
    let context = crate::persist::PersistContext {
        graph_db: &graph_db,
        vector_db: &vector_db,
        embedding_engine: &embedding_engine,
        db,
        ledger: id,
        // The DLT step never recorded edge evidence: it stores no chunk.
        evidence: None,
        user_id: None,
        config,
        run_chunk_documents: None,
        index_edge_types: true,
    };
    let group = crate::persist::PersistGroup {
        dlt: Some(&artifacts),
        ..crate::persist::PersistGroup::empty()
    };
    crate::persist::persist_group(
        group,
        &mut crate::persist::PersistState::default(),
        &context,
    )
    .await
}

/// What the DLT step writes: its schema nodes and edges, and what attributes
/// them to data items in the ledger (see [`dlt_provenance_rows`]).
#[derive(Debug, Clone, Default)]
pub(crate) struct DltArtifacts {
    /// SchemaTable, SchemaRelationship and DltColumn nodes, as raw JSON.
    pub(crate) schema_nodes: Vec<serde_json::Value>,
    /// `is_row_of`, foreign-key, schema and column-value edges.
    pub(crate) edges: Vec<EdgeData>,
    /// `DltRow` chunk id → its document.
    pub(crate) row_chunk_docs: HashMap<Uuid, Uuid>,
    /// `DltColumn` node id → every row document referencing it.
    pub(crate) column_value_owners: BTreeMap<Uuid, BTreeSet<Uuid>>,
}

/// Ownership rows for the DLT teardown's schema nodes and FK edges.
///
/// Attribution follows the two precedents already in the ledger rather than a
/// third rule of its own:
///
/// - `Uuid::nil()` where an artifact genuinely spans data items — a SchemaTable
///   node is shared by every row-document of that table, and the table→
///   relationship→table edges belong to the schema, not to a row. This is the
///   same shape the structural edges and EntityType rows already use.
/// - the producing document's id for the row-level edges (`is_row_of`, the FK
///   row references and the column-value edges), whose source node is that
///   document's `DltRow` chunk (`row_chunk_docs` maps chunk id to document id).
/// - one row per referencing row document for a `DltColumn` node
///   (`column_owners`), as Python registers its value nodes against the
///   producing data item, so deleting one row item keeps a value another row
///   still shares and drops it with its last referencing row.
///
/// `indexed_fields` names the collections [`index_dlt_schema_nodes`] writes, so
/// a delete reaches them.
pub(crate) fn dlt_provenance_rows(
    id: LedgerIdentity,
    schema_nodes: &[serde_json::Value],
    edges: &[cognee_graph::EdgeData],
    row_chunk_docs: &HashMap<Uuid, Uuid>,
    column_owners: &BTreeMap<Uuid, BTreeSet<Uuid>>,
) -> (
    Vec<cognee_database::GraphNode>,
    Vec<cognee_database::GraphEdge>,
) {
    use cognee_database::{GraphEdge, GraphNode};

    let mut prov_nodes: Vec<GraphNode> = Vec::new();
    for node in schema_nodes {
        let Some(node_id) = node
            .get("id")
            .and_then(|v| v.as_str())
            .and_then(|s| Uuid::parse_str(s).ok())
        else {
            continue;
        };
        let node_type = node
            .get("data_type")
            .and_then(|v| v.as_str())
            .unwrap_or("SchemaTable")
            .to_string();
        let label = node
            .get("name")
            .and_then(|v| v.as_str())
            .map(str::to_string);

        let owners: Vec<Uuid> = match column_owners.get(&node_id) {
            Some(docs) if !docs.is_empty() => docs.iter().copied().collect(),
            _ => vec![Uuid::nil()],
        };
        for data_id in owners {
            prov_nodes.push(GraphNode {
                id: provenance_node_id(id.tenant_id, id.user_id, id.dataset_id, data_id, node_id),
                slug: node_id,
                user_id: id.user_id,
                data_id,
                dataset_id: id.dataset_id,
                pipeline_run_id: id.pipeline_run_id,
                label: label.clone(),
                indexed_fields: json!(dlt_index_fields(&node_type)),
                node_type: node_type.clone(),
                attributes: Some(node.clone()),
                created_at: Utc::now(),
            });
        }
    }

    let mut prov_edges: Vec<GraphEdge> = Vec::new();
    for (source, target, relationship_name, properties) in edges {
        let source_id = Uuid::parse_str(source).unwrap_or(Uuid::nil());
        let target_id = Uuid::parse_str(target).unwrap_or(Uuid::nil());
        // A row-level edge leaves the DltRow chunk node of the document it was
        // built from; a schema-level one leaves a SchemaTable /
        // SchemaRelationship node.
        let data_id = row_chunk_docs
            .get(&source_id)
            .copied()
            .unwrap_or_else(Uuid::nil);

        let attributes = if properties.is_empty() {
            None
        } else {
            Some(serde_json::Value::Object(
                properties
                    .iter()
                    .map(|(k, v)| (k.to_string(), v.clone()))
                    .collect(),
            ))
        };

        prov_edges.push(GraphEdge {
            id: provenance_edge_id(
                id.tenant_id,
                id.user_id,
                id.dataset_id,
                data_id,
                source_id,
                relationship_name,
                target_id,
            ),
            slug: triplet_slug(source_id, relationship_name, target_id),
            user_id: id.user_id,
            data_id,
            dataset_id: id.dataset_id,
            pipeline_run_id: id.pipeline_run_id,
            source_node_id: source_id,
            destination_node_id: target_id,
            relationship_name: relationship_name.clone(),
            label: None,
            attributes,
            created_at: Utc::now(),
        });
    }

    (prov_nodes, prov_edges)
}

/// The fields Python indexes for a DLT schema node type (its `metadata.index_fields`).
fn dlt_index_fields(node_type: &str) -> &'static [&'static str] {
    match node_type {
        "SchemaTable" | "SchemaRelationship" => &["description", "name"],
        "DltColumn" => &["properties"],
        _ => &[],
    }
}

/// A DLT cell value as text: strings as they are, numbers in JSON form and
/// booleans as Python's `str()` renders them (`True` / `False`), so the value
/// node's uuid5 id matches Python's. Null, empty and nested values name no value
/// node. (Floats Python and serde_json render differently, e.g. `1e20`, can
/// still diverge.)
fn dlt_cell_text(value: &serde_json::Value) -> Option<String> {
    match value {
        serde_json::Value::String(s) if !s.is_empty() => Some(s.clone()),
        serde_json::Value::Number(n) => Some(n.to_string()),
        serde_json::Value::Bool(b) => Some(if *b { "True" } else { "False" }.to_string()),
        _ => None,
    }
}

/// Embed the DLT schema nodes into one collection per `(type, index field)`:
/// `SchemaTable_{name,description}`, `SchemaRelationship_{name,description}`
/// and `DltColumn_properties`. The payload is Python's `IndexSchema` row, as
/// every other collection's (`index_schema_payload`). Each collection's total is announced before its
/// windows are written, like every other writer.
pub(crate) async fn index_dlt_schema_nodes(
    nodes: &[serde_json::Value],
    identity: LedgerIdentity,
    engine: &Arc<dyn EmbeddingEngine>,
    vector_db: &Arc<dyn VectorDB>,
) -> Result<(), CognifyError> {
    let window = cognee_vector::write_window_points(engine.dimension()).max(1);
    // (node id, node, indexed text) per `(type, field)` collection.
    type Entry<'a> = (Uuid, &'a serde_json::Value, &'a str);
    let mut groups: BTreeMap<(String, &'static str), Vec<Entry<'_>>> = BTreeMap::new();
    for node in nodes {
        let Some(node_type) = node.get("data_type").and_then(|v| v.as_str()) else {
            continue;
        };
        let Some(node_id) = node
            .get("id")
            .and_then(|v| v.as_str())
            .and_then(|s| Uuid::parse_str(s).ok())
        else {
            continue;
        };
        for &field in dlt_index_fields(node_type) {
            if let Some(text) = node
                .get(field)
                .and_then(|v| v.as_str())
                .filter(|t| !t.trim().is_empty())
            {
                groups
                    .entry((node_type.to_string(), field))
                    .or_default()
                    .push((node_id, node, text));
            }
        }
    }

    for ((node_type, field), entries) in groups {
        if !vector_db
            .has_collection(&node_type, field)
            .await
            .map_err(|e| CognifyError::VectorDBError(e.to_string()))?
        {
            vector_db
                .create_collection(&node_type, field, engine.dimension())
                .await
                .map_err(|e| CognifyError::VectorDBError(e.to_string()))?;
        }
        announce_index_write(vector_db, &node_type, field, entries.len()).await?;
        for window_entries in entries.chunks(window) {
            let texts: Vec<&str> = window_entries.iter().map(|(_, _, t)| *t).collect();
            let vectors = engine
                .embed(&texts)
                .await
                .map_err(|e| CognifyError::EmbeddingError(e.to_string()))?;
            let points: Vec<VectorPoint> = window_entries
                .iter()
                .zip(vectors)
                .map(|((node_id, _node, text), vector)| {
                    // Python's `IndexSchema` row, as every other collection
                    // writes it: the `DataPoint` defaults carry
                    // `belongs_to_set` and `importance_weight`.
                    let mut base = DataPoint::new(node_type.as_str(), None);
                    base.id = *node_id;
                    VectorPoint {
                        id: *node_id,
                        vector,
                        metadata: index_schema_payload(
                            &base,
                            (*text).to_string(),
                            &IndexRefs::default(),
                            Some(identity.dataset_id),
                        ),
                    }
                })
                .collect();
            vector_db
                .index_points(&node_type, field, &points)
                .await
                .map_err(|e| CognifyError::VectorDBError(e.to_string()))?;
        }
        info!("Indexed {} DLT {node_type}.{field} points", entries.len());
    }
    Ok(())
}

/// Graph node representing a DLT-ingested relational table.
///
/// Mirrors Python's `SchemaTable` DataPoint model from
/// `cognee/tasks/schema/models.py`.
#[derive(Debug, Serialize)]
struct SchemaTableNode {
    id: String,
    name: String,
    columns: String,
    primary_key: Option<String>,
    foreign_keys: String,
    sample_rows: String,
    row_count_estimate: Option<i64>,
    description: String,
    data_type: String,
}

/// Graph node representing a foreign-key relationship between two tables.
///
/// Mirrors Python's `SchemaRelationship` DataPoint model from
/// `cognee/tasks/schema/models.py`.
#[derive(Debug, Serialize)]
struct SchemaRelationshipNode {
    id: String,
    name: String,
    source_table: String,
    target_table: String,
    relationship_type: String,
    source_column: String,
    target_column: String,
    description: String,
    data_type: String,
}

/// Internal metadata for a DLT source table.
#[derive(Debug)]
struct DltTableMeta {
    schema_info: Option<serde_json::Value>,
    foreign_keys: Vec<serde_json::Value>,
    dlt_db_name: String,
}

// ---------------------------------------------------------------------------
// Provenance stamping helper
// ---------------------------------------------------------------------------

/// Stamp pipeline provenance fields on a [`DataPoint`].
///
/// Called **in-body**, inside each cognify task's closure, because cognify's
/// task outputs are wrapper structs (`ClassifiedDocuments`, `ExtractedChunks`,
/// `ExtractedGraphData`, …) that do not implement `HasDataPoint` and are
/// therefore not recognised by the executor's
/// [`cognee_core::provenance::stamp_tree_dyn`] cascade — the executor walks
/// right past them without stamping the nested DataPoints. Per locked
/// decision 6 of `docs/telemetry/05-datapoint-provenance.md` both mechanisms
/// coexist; the `if dp.source_X.is_none()` guards make double-stamping a
/// no-op, and because these calls run inside the closure they always land
/// *before* the executor's post-task walk.
///
/// Only sets each field if it is currently `None`, so earlier (more specific)
/// stamps are never overwritten.  Mirrors the Python
/// `run_tasks_base.py` post-task provenance stamping.
///
/// `rank` is the 1-based position of the emitting task (one of the
/// `*_TASK_RANK` constants below, or a caller-supplied position via the
/// `make_*_task_with_rank` factories). It is written to
/// `DataPoint.topological_rank` only while that field is still unset — `None`
/// or the `Some(0)` Python sentinel — matching `run_tasks_base.py:69-75`.
/// Pass `0` to skip the rank write entirely.
pub(crate) fn stamp_provenance(
    dp: &mut DataPoint,
    pipeline: &str,
    task: &str,
    user: Option<&str>,
    rank: i32,
) {
    if dp.source_pipeline.is_none() {
        dp.source_pipeline = Some(pipeline.to_string());
    }
    if dp.source_task.is_none() {
        dp.source_task = Some(task.to_string());
    }
    if dp.source_user.is_none() {
        dp.source_user = user.map(String::from);
    }
    if rank > 0 && matches!(dp.topological_rank, None | Some(0)) {
        dp.topological_rank = Some(rank);
    }
}

/// [`stamp_provenance`] on every entity and every one of its types — an
/// entity several documents typed carries several EntityTypes, and each is a
/// node of its own.
///
/// No `topological_rank` is written: Python stamps the nodes graph extraction
/// constructs in `extract_graph_from_data`'s own `_stamp_provenance_deep`,
/// which sets only the pipeline and the task
/// (`extract_graph_from_data.py:90-113,213-220`), and the runner's ranked
/// stamp never reaches them (it skips the chunks they hang off). Their rank
/// stays at the `0` sentinel and the visualization falls back to their stage
/// order. `source_user` is still stamped here, where Python leaves it unset: a
/// documented divergence (SDK-1828 N6), since dropping it would make Rust's
/// provenance less complete.
pub(crate) fn stamp_entity_provenance(
    entities: &mut [GraphNodePair],
    task: &str,
    user: Option<&str>,
) {
    for pair in entities {
        stamp_provenance(
            &mut pair.entity.base,
            COGNIFY_PIPELINE_STAMP_NAME,
            task,
            user,
            0,
        );
        for entity_type in pair.entity_types_mut() {
            stamp_provenance(
                &mut entity_type.base,
                COGNIFY_PIPELINE_STAMP_NAME,
                task,
                user,
                0,
            );
        }
    }
}

// ---------------------------------------------------------------------------
// Cognify routes (SDK-1053): the CODE_REPO route ahead of the standard tasks
// ---------------------------------------------------------------------------

/// Name of the task that runs the code routes ahead of the standard pipeline
/// (Python's CODE_REPO-route task, `extract_code_repo_graph`).
///
/// One Rust task runs both code routes, where Python runs one task per
/// route, so the task is named after the route that ran
/// ([`code_routes_task_name`]): this name whenever a code-repo item is in the
/// run (a mixed run included), and for [`build_cognify_pipeline`], which is
/// built before the items are known; [`EXTRACT_CODE_FILES_GRAPH_TASK_NAME`]
/// when every code-routed item is a per-file code item.
pub const EXTRACT_CODE_REPO_GRAPH_TASK_NAME: &str = "extract_code_repo_graph";

/// Name of the code routes task in a run whose code-routed items are all
/// per-file code items (Python's CODE-route task, `extract_code_files_graph`).
/// See [`EXTRACT_CODE_REPO_GRAPH_TASK_NAME`].
pub const EXTRACT_CODE_FILES_GRAPH_TASK_NAME: &str = "extract_code_files_graph";

/// The name of the code routes task for a run over `items`, so telemetry
/// names the route that ran: [`EXTRACT_CODE_FILES_GRAPH_TASK_NAME`] when
/// every code-routed item takes the per-file CODE route, else
/// [`EXTRACT_CODE_REPO_GRAPH_TASK_NAME`] (a code-repo item, a mixed run, or
/// no code item at all).
pub fn code_routes_task_name(items: &[Data]) -> &'static str {
    use crate::routing::{CognifyRoute, cognify_route_for};
    let mut code_routes = items
        .iter()
        .filter_map(|item| match cognify_route_for(item) {
            Ok(CognifyRoute::Standard) => None,
            route => Some(route),
        })
        .peekable();
    if code_routes.peek().is_some()
        && code_routes.all(|route| matches!(route, Ok(CognifyRoute::Code)))
    {
        EXTRACT_CODE_FILES_GRAPH_TASK_NAME
    } else {
        EXTRACT_CODE_REPO_GRAPH_TASK_NAME
    }
}

/// What [`run_code_routes`] hands the standard pipeline: the standard items,
/// and what the code routes did with the rest.
///
/// The report is seeded into the classify stage's, so a repo item's failure
/// reaches the run result, its sweep and its completion marker like a
/// document's does, and every repo item the routes took on counts in the
/// run's item total ([`FailureReport::routed_items`]).
#[derive(Debug, Clone)]
pub struct RoutedCognifyInput {
    /// The items left for the standard pipeline.
    pub input: CognifyInput,
    /// The code routes' failures and unreached items, and how many items they
    /// took on.
    pub failures: FailureReport,
}

/// How the code routes load a run's code-repo items.
#[derive(Debug, Clone, Default)]
pub enum CodeRepoLoadMode {
    /// cognify's CODE_REPO route: when the dataset holds several code
    /// repositories, the first repo item of the run loads every one of them
    /// from one enola cluster snapshot (with the edges between them), each
    /// under its own row, and the run's other repo items have nothing left to
    /// do (Python `load_dataset_cluster`). A dataset with one repository
    /// keeps the per-repository run.
    #[default]
    Dataset,
    /// Each item's repository on its own enola run (Python
    /// `get_code_graph_tasks(repo_path)`).
    Single,
    /// The item is one member of a cluster snapshot already taken (Python
    /// `get_code_graph_tasks(repo_path, snapshot=..., repo_scope=label)`).
    Member(crate::code_cluster::ClusterMemberLoad),
}

/// Run the non-standard routes of a cognify run and hand the rest on.
///
/// Port of the route split in Python's `cognify()` (`tasks_by_route` and
/// `resolve_cognify_tasks`, `cognify.py:592-604`). Every item is routed by
/// [`crate::routing::cognify_route_for`] before anything is loaded:
///
/// - standard items are returned for the standard pipeline, unchanged;
/// - each code-repo item loads its repository's code graph
///   ([`cognee_code_graph::extract_code_repo_graph`]): the stored manifest
///   names the repository, the row's `external_metadata["node_set"]` tags
///   every code node, and every node and edge the load writes is recorded
///   in the ownership ledger under the row and `pipeline_run_id` (Python's
///   row set: unchanged nodes and edges the graph already had are not), so a
///   failed run's sweep and a later delete find them. No LLM, no embedding. Under
///   [`CodeRepoLoadMode::Dataset`] a dataset of several repositories is
///   loaded as one enola cluster instead (see
///   `code_cluster::load_dataset_cluster`);
/// - each per-file code item (`system_metadata.source == "code"`) loads the
///   code graph of its stored file on its own enola run, staged under its
///   original name in a temporary directory
///   ([`cognee_code_graph::extract_code_file_graph`], Python's CODE route
///   `extract_code_files_graph`): untagged, recorded in the ledger under
///   the row and the run, no LLM, no embedding;
/// - a DLT-source row stamped in `system_metadata`, or a refused (legacy
///   `dlt`) item, fails the whole run before any enola work: Rust has no
///   task list for that route yet, and Python resolves every item's task
///   list before any item runs (`run_tasks.py`), raising for an unmapped or
///   refused one.
///
/// Code items load in input order. A code item (repo or file) that fails to
/// load is a per-item failure, as an item's tasks
/// fail in Python's `run_tasks_data_item` (`run_tasks_data_item.py:279-305`):
/// the manifest read, its node set and the code graph load are all inside
/// it. What happens next follows `failure_policy`, as for a document:
///
/// - [`FailureStop::FailFast`] stops at the first failed repo item, as Python
///   re-raises it (`RAISE_INCREMENTAL_LOADING_ERRORS`). Under
///   [`RollbackScope::WholeRun`] / [`RollbackScope::Nothing`] the item's own
///   error fails the run, as Python's gather re-raises the item's exception
///   (`run_tasks.py:301-318`); under [`RollbackScope::FailedItems`] the rest
///   of the run's items are marked unreached and the run ends with the repo
///   items already loaded as its only survivors.
/// - [`FailureStop::RunToEnd`] records the failure and goes on with the other
///   repo items and every standard item; the end-of-run gate then judges the
///   report ([`FailureReport::is_fatal`]), where a loaded repo item counts as
///   a survivor and keeps its graph and its completion marker under
///   `FailedItems`, as Python's per-item rollback keeps a completed item.
///
/// # Errors
///
/// [`CognifyError::Route`] for a refused item; under `FailFast` without
/// `FailedItems`, the first failing repo item's own error
/// ([`CognifyError::Route`] for an invalid node set,
/// [`CognifyError::StorageError`] for an unreadable manifest,
/// [`CognifyError::CodeGraph`] for what the code graph load raises).
#[allow(clippy::too_many_arguments)]
pub async fn run_code_routes(
    input: &CognifyInput,
    storage: &dyn StorageTrait,
    graph_db: &dyn GraphDBTrait,
    db: &dyn RelationalDb,
    code_graph: &cognee_code_graph::CodeGraphConfig,
    pipeline_run_id: Option<Uuid>,
    failure_policy: FailurePolicy,
    mode: &CodeRepoLoadMode,
    vectors: Option<&cognee_code_graph::CodeGraphVectors>,
) -> Result<RoutedCognifyInput, CognifyError> {
    run_code_routes_completing(
        input,
        storage,
        graph_db,
        db,
        code_graph,
        pipeline_run_id,
        failure_policy,
        mode,
        vectors,
        None,
    )
    .await
}

/// [`run_code_routes`], completing each code item the moment its graph is
/// loaded (SDK-1694 O5b): a code item never reaches the document stage's
/// writer, so this is where it is saved. Its ledger rows went in with its
/// graph ([`code_graph_ledger`]), so a failed run sweeps what it did not
/// complete and keeps what it did.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn run_code_routes_completing(
    input: &CognifyInput,
    storage: &dyn StorageTrait,
    graph_db: &dyn GraphDBTrait,
    db: &dyn RelationalDb,
    code_graph: &cognee_code_graph::CodeGraphConfig,
    pipeline_run_id: Option<Uuid>,
    failure_policy: FailurePolicy,
    mode: &CodeRepoLoadMode,
    vectors: Option<&cognee_code_graph::CodeGraphVectors>,
    completion: Option<&rollback::CompletionLog>,
) -> Result<RoutedCognifyInput, CognifyError> {
    use crate::routing::{CognifyRoute, CognifyRouteError, cognify_route_for};

    let mut standard = Vec::with_capacity(input.data_items.len());
    // The code-routed items, in input order, with their route.
    let mut code_items = Vec::new();
    for item in &input.data_items {
        match cognify_route_for(item)? {
            CognifyRoute::Standard => standard.push(item.clone()),
            route @ (CognifyRoute::CodeRepo | CognifyRoute::Code) => {
                code_items.push((item, route));
            }
            route @ CognifyRoute::DltSource => {
                return Err(CognifyRouteError::UnsupportedRoute {
                    data_id: item.id,
                    route,
                }
                .into());
            }
        }
    }

    let mut failures = FailureReport::with_policy(&failure_policy);
    let mut cluster = crate::code_cluster::ClusterVerdict::default();
    for (index, (item, route)) in code_items.iter().enumerate() {
        failures.note_routed_items(1);
        let loaded = if *route == CognifyRoute::Code {
            load_code_file_item(
                item,
                input,
                storage,
                graph_db,
                db,
                code_graph,
                pipeline_run_id,
            )
            .await
        } else {
            load_code_repo_item(
                item,
                input,
                storage,
                graph_db,
                db,
                code_graph,
                pipeline_run_id,
                mode,
                vectors,
                &mut cluster,
            )
            .await
        };
        let Err(error) = loaded else {
            if let Some(log) = completion {
                log.complete(item.id).await;
            }
            continue;
        };
        warn!(data_id = %item.id, route = %route, "code item failed to load: {error}");
        if failure_policy.stop == FailureStop::FailFast
            && failure_policy.scope != RollbackScope::FailedItems
        {
            return Err(error);
        }
        failures.record_error(
            StageFailure {
                stage: FailureStage::CodeGraph,
                data_id: item.id,
                chunk_id: None,
                error: error.to_string(),
                fails_item: true,
            },
            &error,
        );
        if failure_policy.stop == FailureStop::FailFast {
            // `FailedItems`: stop here and keep what already loaded. Nothing
            // after this item is attempted, standard items included.
            for (later, _) in &code_items[index + 1..] {
                failures.mark_unreached(later.id);
            }
            for item in standard.drain(..) {
                failures.mark_unreached(item.id);
            }
            break;
        }
    }

    Ok(RoutedCognifyInput {
        input: CognifyInput {
            data_items: standard,
            dataset_id: input.dataset_id,
            user_id: input.user_id,
            tenant_id: input.tenant_id,
        },
        failures,
    })
}

/// Load one code repo item's code graph: Python's `extract_code_repo_graph`
/// body for one data item (`tasks/code_graph/code_repo.py`).
///
/// The item's manifest is read, and its directory checked, before the
/// dataset's cluster is considered, as in Python. Its node set is read first
/// (Python reads it after the cluster check, where the member load reads
/// every member's own), so a malformed one fails the item either way.
#[allow(clippy::too_many_arguments)]
async fn load_code_repo_item(
    item: &Data,
    input: &CognifyInput,
    storage: &dyn StorageTrait,
    graph_db: &dyn GraphDBTrait,
    db: &dyn RelationalDb,
    code_graph: &cognee_code_graph::CodeGraphConfig,
    pipeline_run_id: Option<Uuid>,
    mode: &CodeRepoLoadMode,
    vectors: Option<&cognee_code_graph::CodeGraphVectors>,
    cluster: &mut crate::code_cluster::ClusterVerdict,
) -> Result<(), CognifyError> {
    let node_set = crate::routing::code_repo_node_set(item)?;
    let manifest = storage
        .retrieve(&item.raw_data_location)
        .await
        .map_err(|e| CognifyError::StorageError(e.to_string()))?;
    let manifest = String::from_utf8(manifest).map_err(|e| {
        CognifyError::from(cognee_code_graph::CodeGraphError::InvalidRepoItem(format!(
            "the code repo manifest of data item {} is not UTF-8: {e}",
            item.id
        )))
    })?;
    let repo_path = cognee_code_graph::manifest_repo_path(&manifest)?;
    if !repo_path.is_dir() {
        return Err(cognee_code_graph::CodeGraphError::InvalidRepoItem(format!(
            "Code repository '{}' no longer exists; the repo item reads the original directory \
             at cognify time. Re-add the repository from its current location.",
            repo_path.display()
        ))
        .into());
    }
    let ledger = code_graph_ledger(db, input, item.id, pipeline_run_id);
    match mode {
        CodeRepoLoadMode::Member(member) => {
            cognee_code_graph::load_cluster_member(
                graph_db,
                Some(&ledger),
                &member.snapshot,
                &member.repo_path,
                &member.label,
                node_set.as_deref(),
                vectors,
            )
            .await?;
            tracing::info!(
                "Code repo graph extracted for {} ({}).",
                member.repo_path.display(),
                member.label
            );
            return Ok(());
        }
        CodeRepoLoadMode::Dataset => {
            if crate::code_cluster::load_dataset_cluster(
                cluster,
                input,
                graph_db,
                db,
                code_graph,
                pipeline_run_id,
            )
            .await?
            {
                return Ok(());
            }
        }
        CodeRepoLoadMode::Single => {}
    }
    cognee_code_graph::extract_code_repo_graph(
        graph_db,
        Some(&ledger),
        code_graph,
        &manifest,
        node_set.as_deref(),
        vectors,
    )
    .await?;
    Ok(())
}

/// Load one per-file code item's code graph: Python's
/// `extract_code_files_graph` body for one data item
/// (`tasks/code_graph/code_files.py`).
///
/// The stored text is read as Python's text mode reads it (strict UTF-8,
/// universal newlines), then staged and loaded by
/// [`cognee_code_graph::extract_code_file_graph`]: untagged, graph-only,
/// recorded in the ledger under the item's row. Its own enola run, never part
/// of the dataset's repository cluster.
async fn load_code_file_item(
    item: &Data,
    input: &CognifyInput,
    storage: &dyn StorageTrait,
    graph_db: &dyn GraphDBTrait,
    db: &dyn RelationalDb,
    code_graph: &cognee_code_graph::CodeGraphConfig,
    pipeline_run_id: Option<Uuid>,
) -> Result<(), CognifyError> {
    let raw = storage
        .retrieve(&item.raw_data_location)
        .await
        .map_err(|e| CognifyError::StorageError(e.to_string()))?;
    let text = String::from_utf8(raw).map_err(|e| {
        CognifyError::from(cognee_code_graph::CodeGraphError::InvalidCodeItem(format!(
            "the stored text of code data item {} is not UTF-8: {e}",
            item.id
        )))
    })?;
    let content = cognee_ingestion::loaders::universal_newlines(&text);
    let ledger = code_graph_ledger(db, input, item.id, pipeline_run_id);
    cognee_code_graph::extract_code_file_graph(graph_db, Some(&ledger), code_graph, item, &content)
        .await?;
    Ok(())
}

/// The ledger a code repo item's load records its nodes and edges in: the
/// item's row, in the run's dataset, under the run.
pub(crate) fn code_graph_ledger<'a>(
    db: &'a dyn RelationalDb,
    input: &CognifyInput,
    data_id: Uuid,
    pipeline_run_id: Option<Uuid>,
) -> cognee_code_graph::CodeGraphLedger<'a> {
    cognee_code_graph::CodeGraphLedger {
        db,
        owner: cognee_code_graph::CodeGraphOwner {
            tenant_id: input.tenant_id,
            user_id: input.user_id.unwrap_or(DEFAULT_LEDGER_USER_ID),
            dataset_id: input.dataset_id,
            data_id,
            pipeline_run_id,
        },
    }
}

/// Build the [`TypedTask`] that runs [`run_code_routes`]; it takes the run's
/// [`CognifyInput`] and returns the [`RoutedCognifyInput`] the routed classify
/// task ([`make_classify_routed_documents_task`]) takes. The pipeline run id
/// comes from the task context, so the ledger rows name the run.
pub fn make_code_routes_task(
    storage: Arc<dyn StorageTrait>,
    graph_db: Arc<dyn GraphDBTrait>,
    db: Arc<dyn RelationalDb>,
    code_graph: cognee_code_graph::CodeGraphConfig,
    failure_policy: FailurePolicy,
    mode: CodeRepoLoadMode,
    vectors: Option<cognee_code_graph::CodeGraphVectors>,
) -> TypedTask<CognifyInput, RoutedCognifyInput> {
    code_routes_task(
        storage,
        graph_db,
        db,
        code_graph,
        failure_policy,
        mode,
        vectors,
        None,
    )
}

/// [`make_code_routes_task`], completing each loaded code item through the
/// run's log ([`run_code_routes_completing`]).
#[allow(clippy::too_many_arguments)]
fn code_routes_task(
    storage: Arc<dyn StorageTrait>,
    graph_db: Arc<dyn GraphDBTrait>,
    db: Arc<dyn RelationalDb>,
    code_graph: cognee_code_graph::CodeGraphConfig,
    failure_policy: FailurePolicy,
    mode: CodeRepoLoadMode,
    vectors: Option<cognee_code_graph::CodeGraphVectors>,
    completion: Option<crate::config::CompletionHandle>,
) -> TypedTask<CognifyInput, RoutedCognifyInput> {
    TypedTask::async_fn(move |input: &CognifyInput, ctx| {
        let input = input.clone();
        let storage = Arc::clone(&storage);
        let graph_db = Arc::clone(&graph_db);
        let db = Arc::clone(&db);
        let code_graph = code_graph.clone();
        let mode = mode.clone();
        let vectors = vectors.clone();
        let completion = completion.clone();
        let pipeline_run_id = pipeline_run_id_from_ctx(&ctx);
        Box::pin(async move {
            let routed = run_code_routes_completing(
                &input,
                &*storage,
                &*graph_db,
                &*db,
                &code_graph,
                pipeline_run_id,
                failure_policy,
                &mode,
                vectors.as_ref(),
                completion.as_ref().map(|handle| handle.0.as_ref()),
            )
            .await?;
            Ok(Box::new(routed))
        })
    })
}

/// Whether a run over `items` needs [`make_code_routes_task`] ahead of the
/// standard tasks: some item does not take the standard route.
fn needs_code_routes(items: &[Data]) -> bool {
    items.iter().any(|item| {
        !matches!(
            crate::routing::cognify_route_for(item),
            Ok(crate::routing::CognifyRoute::Standard)
        )
    })
}

// ---------------------------------------------------------------------------
// The code graph pipeline (SDK-1053 O5): remember(content_type="code")
// ---------------------------------------------------------------------------

/// The pipeline name `remember(content_type="code")` records its runs under,
/// and the second `pipeline_status` entry a built repository is stamped with
/// (Python `refresh_dataset_code_graph`, `run_custom_pipeline(...,
/// pipeline_name="code_graph_pipeline")`). Dataset status for this pipeline
/// (`GET /v1/datasets/status?pipeline=code_graph_pipeline`) reads these runs.
pub const CODE_GRAPH_PIPELINE_NAME: &str = "code_graph_pipeline";

/// Build the code graph of each code-repo item in one `code_graph_pipeline`
/// run, and return the run's id.
///
/// Port of one `run_custom_pipeline(tasks=get_code_graph_tasks(...),
/// pipeline_name="code_graph_pipeline")` of Python's
/// `refresh_dataset_code_graph`. The run's one task is the CODE_REPO adapter
/// the cognify route uses ([`make_code_routes_task`]), so both build the same
/// graph through one builder; only the run's name differs. As in Python's
/// `run_custom_pipeline` the run is not incremental: an item already built is
/// built again. Each item must be a code-repo item (a refused one fails the
/// run before any enola work).
///
/// On success every item is stamped complete under both
/// [`COGNIFY_PIPELINE_STAMP_NAME`] and [`CODE_GRAPH_PIPELINE_NAME`] (Python
/// `mark_data_processed(..., pipeline_names=("cognify_pipeline",
/// "code_graph_pipeline"))`), so a later `cognify()` of the dataset does not
/// rerun enola for it. On failure the run is swept as a failed cognify run
/// is ([`CognifyConfig::rollback_scope`]) and the error returned.
///
/// Runs under the dataset's lock and in its scope, as [`cognify`] does.
///
/// `mode` says how the items load: [`CodeRepoLoadMode::Single`] runs enola
/// on each item's repository, [`CodeRepoLoadMode::Member`] loads the one item
/// as a member of a cluster snapshot already taken (see
/// [`crate::code_cluster::refresh_dataset_code_graph`]).
///
/// # Errors
///
/// [`CognifyError::CodeGraph`] for a non-code-repo item or what the graph load
/// raises, and what [`run_code_routes`] raises.
#[allow(clippy::too_many_arguments)]
pub async fn run_code_graph_pipeline(
    data_items: Vec<Data>,
    dataset_id: Uuid,
    user_id: Option<Uuid>,
    user_email: Option<String>,
    tenant_id: Option<Uuid>,
    storage: Arc<dyn StorageTrait>,
    graph_db: Arc<dyn GraphDBTrait>,
    vector_db: Arc<dyn VectorDB>,
    database: Arc<dyn RelationalDb>,
    pipeline_run_repo: Arc<dyn PipelineRunRepository>,
    thread_pool: Arc<dyn CpuPool>,
    config: &CognifyConfig,
    mode: CodeRepoLoadMode,
    vectors: Option<cognee_code_graph::CodeGraphVectors>,
) -> Result<Uuid, CognifyError> {
    for item in &data_items {
        if !matches!(
            crate::routing::cognify_route_for(item),
            Ok(crate::routing::CognifyRoute::CodeRepo)
        ) {
            // Python `extract_code_repo_graph`'s refusal.
            return Err(cognee_code_graph::CodeGraphError::InvalidRepoItem(format!(
                "Data item {} is not a code repo manifest (system_metadata.source != \
                 'code_repo'); it must not reach the CODE_REPO route.",
                item.id
            ))
            .into());
        }
    }
    DatasetLocks::global()
        .hold(
            [dataset_id],
            cognee_models::dataset_scope::with_dataset(
                dataset_id,
                Box::pin(run_code_graph_pipeline_in_scope(
                    data_items,
                    dataset_id,
                    user_id,
                    user_email,
                    tenant_id,
                    storage,
                    graph_db,
                    vector_db,
                    database,
                    pipeline_run_repo,
                    thread_pool,
                    config,
                    mode,
                    vectors,
                )),
            ),
        )
        .await
}

/// [`run_code_graph_pipeline`], already under the dataset's lock and scope.
#[allow(clippy::too_many_arguments)]
async fn run_code_graph_pipeline_in_scope(
    data_items: Vec<Data>,
    dataset_id: Uuid,
    user_id: Option<Uuid>,
    user_email: Option<String>,
    tenant_id: Option<Uuid>,
    storage: Arc<dyn StorageTrait>,
    graph_db: Arc<dyn GraphDBTrait>,
    vector_db: Arc<dyn VectorDB>,
    database: Arc<dyn RelationalDb>,
    pipeline_run_repo: Arc<dyn PipelineRunRepository>,
    thread_pool: Arc<dyn CpuPool>,
    config: &CognifyConfig,
    mode: CodeRepoLoadMode,
    vectors: Option<cognee_code_graph::CodeGraphVectors>,
) -> Result<Uuid, CognifyError> {
    let processed: Vec<Uuid> = data_items.iter().map(|item| item.id).collect();
    // A repository that fails to load fails the run, as the task raises in
    // Python's `run_custom_pipeline`: nothing here judges a failure report
    // the way cognify's end-of-run gate does, so a recorded (not raised)
    // failure would be stamped complete. The sweep still follows the
    // configured `rollback_scope` (`rollback::on_run_failed` below).
    let failure_policy = FailurePolicy {
        stop: FailureStop::FailFast,
        scope: RollbackScope::WholeRun,
        ..config.failure_policy()
    };
    let mut pipeline = PipelineBuilder::new_with_task(
        CODE_GRAPH_PIPELINE_NAME,
        make_code_routes_task(
            Arc::clone(&storage),
            Arc::clone(&graph_db),
            Arc::clone(&database),
            config.code_graph.clone(),
            failure_policy,
            mode,
            vectors,
        ),
    )
    .with_first_task_name(EXTRACT_CODE_REPO_GRAPH_TASK_NAME)
    .with_name(CODE_GRAPH_PIPELINE_NAME)
    .build();

    let pipeline_ctx = PipelineContext {
        pipeline_id: pipeline.id,
        pipeline_name: CODE_GRAPH_PIPELINE_NAME.to_string(),
        user_id,
        tenant_id,
        dataset_id: Some(dataset_id),
        current_data: None,
        run_id: None,
        user_email,
        provenance_visited: Arc::new(std::sync::Mutex::new(std::collections::HashSet::new())),
    };
    let (_cancel_handle, ctx) = TaskContextBuilder::new()
        .thread_pool(thread_pool)
        .database(Arc::clone(&database))
        .graph_db(Arc::clone(&graph_db))
        .vector_db(Arc::clone(&vector_db))
        .pipeline_context(pipeline_ctx)
        .build()
        .map_err(|e| CognifyError::ContextBuild(e.to_string()))?;
    let input = CognifyInput {
        data_items,
        dataset_id,
        user_id,
        tenant_id,
    };
    let inputs: Vec<Arc<dyn Value>> = vec![Arc::new(input) as Arc<dyn Value>];

    // The same run bookkeeping as `cognify`: the run id is captured on every
    // exit path for the sweep, and the ownership marker lets startup recovery
    // retire a run whose process died.
    let watcher = rollback::RunIdCapturingWatcher::new(Arc::clone(&pipeline_run_repo));
    let mut ownership = config
        .run_ownership_dir
        .as_deref()
        .map(cognee_core::RunOwnership::acquire);
    pipeline.recovery_lock = ownership
        .as_ref()
        .and_then(cognee_core::RunOwnership::token);
    let executed = cognee_core::pipeline::execute(&pipeline, inputs, Arc::new(ctx), &watcher)
        .await
        .map_err(unwrap_execution_error);
    if let Some(ownership) = ownership.as_mut()
        && !watcher.terminal_write_failed()
    {
        ownership.mark_closed();
    }

    let run_ctx = rollback::RunContext {
        database: Arc::clone(&database),
        graph_db,
        vector_db,
        repo: pipeline_run_repo,
        dataset_id,
        pipeline_run_id: watcher.run_id(),
        pipeline_id: watcher.pipeline_id(),
        pipeline_name: CODE_GRAPH_PIPELINE_NAME,
        processed: processed.clone(),
        // One repository per run, stamped only once the run succeeded.
        completed: BTreeSet::new(),
        config,
    };
    if let Err(e) = executed {
        rollback::on_run_failed(&run_ctx, &e, true).await;
        return Err(e);
    }
    let run_id = watcher.run_id().ok_or_else(|| {
        CognifyError::Execute("the code graph pipeline completed without a run id".to_string())
    })?;

    // Python stamps both entries unconditionally once the run succeeded. A
    // failed write costs only a rebuild on the next cognify(), so it is a
    // warning, as cognify's own marker writes are.
    for data_id in processed {
        for name in [COGNIFY_PIPELINE_STAMP_NAME, CODE_GRAPH_PIPELINE_NAME] {
            if let Err(e) = cognee_database::ProvenanceDb::mark_pipeline_status_complete(
                &*database, data_id, dataset_id, name,
            )
            .await
            {
                warn!(
                    data_id = %data_id,
                    dataset_id = %dataset_id,
                    pipeline = name,
                    "code graph pipeline: failed to write the completion marker: {e}"
                );
            }
        }
    }
    Ok(run_id)
}

// ---------------------------------------------------------------------------
// Convenience function: sequential execution of all tasks
// ---------------------------------------------------------------------------

/// Run the complete cognify pipeline on a set of Data items.
///
/// Executes the stages in order: classify → chunk → graph extraction and
/// summarization (concurrently, one fused stage) → add data points
/// (embed + index).
///
/// For composable pipeline-based execution (with concurrency, retry, progress
/// tracking), use [`build_cognify_pipeline`] + [`cognee_core::execute`].
///
/// The whole run — the completion markers and the rollback included — runs in
/// `dataset_id`'s [`cognee_models::dataset_scope`], so under per-dataset
/// storage (`ENABLE_BACKEND_ACCESS_CONTROL`) every graph and vector call
/// reaches that dataset's own databases.
#[allow(clippy::too_many_arguments)]
pub async fn cognify(
    data_items: Vec<Data>,
    dataset_id: Uuid,
    user_id: Option<Uuid>,
    user_email: Option<String>,
    tenant_id: Option<Uuid>,
    llm: Arc<dyn Llm>,
    storage: Arc<dyn StorageTrait>,
    graph_db: Arc<dyn GraphDBTrait>,
    vector_db: Arc<dyn VectorDB>,
    embedding_engine: Arc<dyn EmbeddingEngine>,
    database: Arc<dyn RelationalDb>,
    pipeline_run_repo: Arc<dyn PipelineRunRepository>,
    thread_pool: Arc<dyn CpuPool>,
    ontology_resolver: Arc<dyn OntologyResolver>,
    config: &CognifyConfig,
) -> Result<CognifyResult, CognifyError> {
    // Python's cognify runs under the dataset's lock, so add, cognify, memify,
    // improve and forget on one dataset queue one after another. Re-entrant
    // for a caller that already holds it (an improve stage).
    cognee_core::DatasetLocks::global()
        .hold(
            [dataset_id],
            cognee_models::dataset_scope::with_dataset(
                dataset_id,
                // Boxed: the run's future is large, and inline it made every
                // caller's future (remember, improve's cognify-backed stages)
                // overflow a 2 MiB thread stack in debug builds.
                Box::pin(cognify_in_scope(
                    data_items,
                    dataset_id,
                    user_id,
                    user_email,
                    tenant_id,
                    llm,
                    storage,
                    graph_db,
                    vector_db,
                    embedding_engine,
                    database,
                    pipeline_run_repo,
                    thread_pool,
                    ontology_resolver,
                    config,
                )),
            ),
        )
        .await
}

/// [`cognify`], already inside the dataset's scope.
#[allow(clippy::too_many_arguments)]
async fn cognify_in_scope(
    data_items: Vec<Data>,
    dataset_id: Uuid,
    user_id: Option<Uuid>,
    user_email: Option<String>,
    tenant_id: Option<Uuid>,
    llm: Arc<dyn Llm>,
    storage: Arc<dyn StorageTrait>,
    graph_db: Arc<dyn GraphDBTrait>,
    vector_db: Arc<dyn VectorDB>,
    embedding_engine: Arc<dyn EmbeddingEngine>,
    database: Arc<dyn RelationalDb>,
    pipeline_run_repo: Arc<dyn PipelineRunRepository>,
    thread_pool: Arc<dyn CpuPool>,
    ontology_resolver: Arc<dyn OntologyResolver>,
    config: &CognifyConfig,
) -> Result<CognifyResult, CognifyError> {
    config
        .validate()
        .map_err(|e| CognifyError::ConfigError(e.to_string()))?;
    // Before any chunking or LLM work (Python checks when it builds the
    // configured resolver, and again before matching).
    if config.ontology_mode.is_strict() {
        cognee_ontology::ensure_ontology_usable_in_strict_mode(ontology_resolver.as_ref())
            .map_err(|e| CognifyError::EmptyOntologyInStrictMode(e.to_string()))?;
    }

    // Auto-calculate chunk size when the caller is using the default value.
    // Matches Python's `get_max_chunk_tokens()` from
    // `cognee/infrastructure/llm/utils.py`. Locked Decision 6: this mutation
    // happens **before** `pipeline::execute` so the executor sees a frozen
    // config in `build_cognify_pipeline`.
    let effective_config = if config.max_chunk_size.is_none() {
        let cfg = config
            .clone()
            .with_auto_chunk_size(embedding_engine.as_ref(), llm.as_ref());
        info!("Auto-calculated max_chunk_size: {}", cfg.chunk_size());
        // Re-validate: the first `validate()` above runs while the size is
        // still unset, so any rule keyed on the resolved size is only checkable
        // here. There is no such rule at the moment — the `chunk_overlap <
        // max_chunk_size` one was removed as a Python-parity fix (Python
        // validates chunk_overlap nowhere, and nothing in Rust reads the field),
        // and `fit_token_budget` clamps to >= 1 so `max_chunk_size != 0` cannot
        // trip either. Kept so a future size-dependent rule is enforced on the
        // auto path too, which is exactly where the last one was missed.
        cfg.validate()
            .map_err(|e| CognifyError::ConfigError(e.to_string()))?;
        cfg
    } else {
        config.clone()
    };

    info!(
        "Starting cognify pipeline with config: chunks_per_batch={}, max_chunk_size={}",
        effective_config.chunks_per_batch,
        effective_config.chunk_size()
    );

    // ── Serialization (Python `run_pipeline_per_dataset`) ───────────────────
    // Concurrent runs on one dataset are serialized by the per-dataset lock:
    // a second cognify of the same dataset waits for the first instead of
    // being refused, and different datasets run in parallel. Python takes
    // `get_dataset_lock(dataset.id)` around the whole per-dataset run and has
    // had no run-history gate since `dc0b4ad6a` ("concurrent runs are kept
    // safe by the per-dataset lock, not by this check"); the cache gate, the
    // `AlreadyRunning` refusal and the database claim are gone with it.
    // Already-processed items are skipped per item by the completion markers
    // below, not by the dataset's run history.
    //
    // The lock is in-process, as in Python; `add` and `delete` take it from
    // the same registry. A killed process is recovered at the next startup
    // from the run's ownership marker (`cognee_delete::recover_stale_pipeline_runs`).
    let pipeline_name: &str = COGNIFY_PIPELINE_STAMP_NAME;
    DatasetLocks::global()
        .hold([dataset_id], async {
            // ── Empty-document short-circuit ────────────────────────────────────────
            // Preserved from the pre-executor path: a caller passing zero documents
            // gets back an empty result without paying for pipeline / context
            // construction or a no-op LLM round-trip.
            if data_items.is_empty() {
                return Ok(CognifyResult::empty());
            }
            // The items as the caller handed them, for the per-item outcome
            // (SDK-1694 O8), which follows their order.
            let input_ids: Vec<Uuid> = data_items.iter().map(|item| item.id).collect();
            // What the completion markers skip below.
            let mut already_completed: BTreeSet<Uuid> = BTreeSet::new();

            // ── Completion markers: skip what an earlier run finished ───────────
            // `incremental_loading` (default on) finally means something here.
            // Python skips per item inside `run_tasks_data_item_incremental`; Rust
            // skips for the dataset, before the pipeline is built, so a skipped
            // item is never classified, never chunked and never sent to an LLM.
            // A row routing refuses (a legacy per-row DLT record, a DLT-source
            // row) is never dropped as complete: the run's route task refuses it, so an
            // earlier run that completed it cannot turn the refusal into a
            // silent skip. Python resolves the route before its per-item
            // incremental skip.
            let data_items = if effective_config.incremental_loading {
                let refused: HashSet<Uuid> = data_items
                    .iter()
                    .filter(|item| {
                        !matches!(
                            crate::routing::cognify_route_for(item),
                            Ok(crate::routing::CognifyRoute::Standard
                                | crate::routing::CognifyRoute::Code
                                | crate::routing::CognifyRoute::CodeRepo)
                        )
                    })
                    .map(|item| item.id)
                    .collect();
                // Refused rows are not offered, so its "skipped" log counts
                // only rows that really are skipped.
                let offered: Vec<Data> = data_items
                    .iter()
                    .filter(|item| !refused.contains(&item.id))
                    .cloned()
                    .collect();
                let offered_ids: Vec<Uuid> = offered.iter().map(|item| item.id).collect();
                let pending: HashSet<Uuid> =
                    rollback::drop_already_complete(&*database, dataset_id, offered)
                        .await?
                        .iter()
                        .map(|item| item.id)
                        .collect();
                already_completed = offered_ids
                    .into_iter()
                    .filter(|id| !pending.contains(id))
                    .collect();
                data_items
                    .into_iter()
                    .filter(|item| pending.contains(&item.id) || refused.contains(&item.id))
                    .collect()
            } else {
                data_items
            };
            if data_items.is_empty() {
                // Everything this dataset holds was cognified by an earlier run.
                // Re-cognifying a complete dataset is a no-op — the behaviour
                // change `incremental_loading` has been promising all along.
                info!(
                    dataset_id = %dataset_id,
                    "cognify: every data item is already cognified; nothing to do"
                );
                let mut result = CognifyResult::empty();
                result.already_completed = true;
                result.items = crate::pipeline::item_outcomes(
                    &input_ids,
                    &crate::pipeline::ItemOutcomeSets {
                        already_completed: &already_completed,
                        completed: &BTreeSet::new(),
                        report: &FailureReport::default(),
                        run_completed: true,
                    },
                );
                // The latest completed run, so the no-op names the run that did
                // the work.
                result.prior_pipeline_run_id = match pipeline_run_repo
                    .get_pipeline_run_by_dataset(dataset_id, pipeline_name)
                    .await
                    .map_err(|e| CognifyError::DatabaseError(e.to_string()))?
                {
                    Some(run) if matches!(run.status, PipelineRunStatus::Completed) => {
                        Some(run.pipeline_run_id)
                    }
                    _ => None,
                };
                // Python still runs the pipeline over the dataset and skips each
                // completed item inside it, so the second run has its own
                // STARTED / COMPLETED pair. Rust skips before building the
                // pipeline; the pair is written here.
                result.pipeline_run_id = Some(
                    record_run_without_work(
                        &pipeline_run_repo,
                        pipeline_name,
                        user_id,
                        tenant_id,
                        dataset_id,
                        effective_config.run_ownership_dir.as_deref(),
                    )
                    .await?,
                );
                return Ok(result);
            }
            // The items this run is responsible for: what it marks complete on
            // success, and what its run record names.
            let processed_ids: Vec<Uuid> = data_items.iter().map(|item| item.id).collect();

            // ── Per-document completion (SDK-1694 O5b) ──────────────────────
            // Under `FailedItems` each document is completed — saved and, with
            // `incremental_loading`, marked — the moment it is done, and a run
            // that fails later keeps it, as Python's rollback keeps the items
            // its failed run stamped. The stages reach the log through the
            // run's config.
            let completion = (effective_config.failure_policy().scope
                == RollbackScope::FailedItems)
                .then(|| {
                    Arc::new(rollback::CompletionLog::new(
                        Arc::clone(&database),
                        dataset_id,
                        effective_config.incremental_loading,
                    ))
                });
            // ── Early chunk indexing (SDK-1694 F2) ──────────────────────────
            // Python's `indexing_pipeline`: the document stage writes the
            // chunks under a run of their own before its first LLM call.
            let early_indexing = effective_config.early_chunk_indexing.then(|| {
                crate::config::EarlyIndexingHandle(Arc::new(
                    crate::early_indexing::EarlyIndexing::new(
                        Arc::clone(&pipeline_run_repo),
                        tenant_id,
                    ),
                ))
            });
            let effective_config = CognifyConfig {
                completion: completion.clone().map(crate::config::CompletionHandle),
                early_indexing,
                ..effective_config.clone()
            };

            // ── The pipeline ────────────────────────────────────────────────────
            // One pipeline, as in Python: the event-graph `temporal_cognify`
            // variant is gone (SDK-1039, Python SDK-1115). Default cognify writes
            // dates as `Timestamp` nodes, which TEMPORAL search reranks by.
            //
            // The run's ownership marker (Python `pipeline_run_ownership()` in
            // `run_tasks`): held for the run's lifetime and recorded in the
            // `STARTED` row, so startup recovery can prove a run abandoned. Marked
            // closed once the run reached a terminal status; a process that dies
            // mid-run leaves it behind, with its OS lock released.
            let mut pipeline = build_standard_cognify_pipeline(
                Arc::clone(&storage),
                Arc::clone(&graph_db),
                Arc::clone(&vector_db),
                Arc::clone(&embedding_engine),
                Arc::clone(&llm),
                Arc::clone(&database),
                Arc::clone(&ontology_resolver),
                effective_config.clone(),
            );
            // ── Routes (SDK-1053) ───────────────────────────────────────────
            // Python runs each item down its route's task list in one
            // `cognify_pipeline` run. Here the code routes run as the run's
            // first task and hand only the standard items to classify, so
            // every item still shares this one run and its completion
            // markers. A dataset of standard items keeps the plain pipeline.
            if needs_code_routes(&data_items) {
                add_code_routes(
                    &mut pipeline,
                    Arc::clone(&storage),
                    Arc::clone(&graph_db),
                    Arc::clone(&database),
                    &effective_config,
                    code_routes_task_name(&data_items),
                )?;
            }

            // The executor re-derives `PipelineRunInfo.pipeline_id` from
            // `(pipeline.name, user_id, dataset_id)`; we still carry `pipeline.id`
            // through `PipelineContext` as the placeholder.
            let pipeline_ctx = PipelineContext {
                pipeline_id: pipeline.id,
                pipeline_name: pipeline.name.clone().unwrap_or_default(),
                user_id,
                tenant_id,
                dataset_id: Some(dataset_id),
                current_data: None,
                run_id: None,
                user_email: user_email.clone(),
                provenance_visited: Arc::new(std::sync::Mutex::new(
                    std::collections::HashSet::new(),
                )),
            };

            let (_cancel_handle, ctx) = TaskContextBuilder::new()
                .thread_pool(thread_pool)
                .database(Arc::clone(&database))
                .graph_db(Arc::clone(&graph_db))
                .vector_db(Arc::clone(&vector_db))
                .pipeline_context(pipeline_ctx)
                .build()
                .map_err(|e| CognifyError::ContextBuild(e.to_string()))?;
            let ctx = Arc::new(ctx);

            let input = CognifyInput {
                data_items,
                dataset_id,
                user_id,
                tenant_id,
            };
            let inputs: Vec<Arc<dyn Value>> = vec![Arc::new(input) as Arc<dyn Value>];

            // Decision 11 (gap 08-07): `DbPipelineWatcher` persists the
            // `pipeline_runs` trail through the caller-supplied repository.
            // Embedded callers pass `NoopPipelineRunRepository`; CLI / HTTP callers
            // pass a `SeaOrmPipelineRunRepository` to surface rows in the
            // `/api/v1/activity/pipeline-runs` endpoint.
            //
            // Wrapped in `RunIdCapturingWatcher` so the run id is in hand on every
            // exit path. The executor mints it internally and hands it to tasks
            // through a cloned context, so a run that *fails* leaves no result to
            // read it from — and a sweep with no run to select on would silently
            // remove nothing.
            let watcher = rollback::RunIdCapturingWatcher::new(Arc::clone(&pipeline_run_repo));
            // One cognify run is one bulk load for the vector store: a backend
            // may defer per-row ANN index maintenance until the scope ends. The
            // hint never changes results, so a failure to open or close the scope
            // is logged, not returned (the rows are written either way).
            //
            // Held as a `BulkLoadGuard` rather than a `begin` / `end` pair around
            // the await, because this future does not always run to completion:
            // an HTTP caller can disconnect, a caller can wrap the run in
            // `tokio::time::timeout` or race it in a `select!`, and a panic in the
            // executor unwinds straight past a trailing statement. A missed close
            // leaves a counting backend's scope depth above zero forever, and from
            // then on every collection it defers loses its ANN index permanently.
            // The guard's `Drop` closes the scope synchronously on those paths and
            // leaves the deferred maintenance to the next load or to `close()`.
            let bulk = match BulkLoadGuard::begin(vector_db.as_ref()).await {
                Ok(guard) => Some(guard),
                Err(e) => {
                    warn!(error = %e, "cognify: vector store rejected the bulk-load scope");
                    None
                }
            };
            // Taken right before the run, so no early return above strands a
            // marker that no row names.
            let mut ownership = effective_config
                .run_ownership_dir
                .as_deref()
                .map(cognee_core::RunOwnership::acquire);
            pipeline.recovery_lock = ownership
                .as_ref()
                .and_then(cognee_core::RunOwnership::token);
            let executed = cognee_core::pipeline::execute(&pipeline, inputs, ctx, &watcher)
                .await
                .map_err(unwrap_execution_error);
            // Whichever way it ended, the executor wrote the run's terminal row
            // (or never started one), so there is nothing left to recover. When
            // that write failed the run is still `STARTED`: the marker stays so
            // startup recovery can retire it (Python closes it only after
            // `log_pipeline_run_complete` / `_error` returned,
            // `run_tasks.py:342,403`).
            if let Some(ownership) = ownership.as_mut()
                && !watcher.terminal_write_failed()
            {
                ownership.mark_closed();
            }
            if let Some(bulk) = bulk
                && let Err(e) = bulk.finish().await
            {
                warn!(error = %e, "cognify: vector store failed to finish its bulk load");
            }

            // ── The policy layer ────────────────────────────────────────────────
            // Everything from here on is `rollback`'s decision: which scope to
            // sweep, which items to mark complete, and what the run record says.
            let run_ctx = rollback::RunContext {
                database: Arc::clone(&database),
                graph_db: Arc::clone(&graph_db),
                vector_db: Arc::clone(&vector_db),
                repo: Arc::clone(&pipeline_run_repo),
                dataset_id,
                pipeline_run_id: watcher.run_id(),
                pipeline_id: watcher.pipeline_id(),
                pipeline_name,
                processed: processed_ids,
                // Read once the run is over: nothing completes after this.
                completed: completion
                    .as_ref()
                    .map(|log| log.completed())
                    .unwrap_or_default(),
                config: &effective_config,
            };

            // The per-item outcome of an errored run rides on its failure
            // report, read after the rollback so `Completed` names only what
            // the run kept.
            let with_item_outcomes = |mut error: CognifyError| {
                if let CognifyError::RunFailed { report } = &mut error {
                    let outcomes = crate::pipeline::item_outcomes(
                        &input_ids,
                        &crate::pipeline::ItemOutcomeSets {
                            already_completed: &already_completed,
                            completed: &run_ctx.completed,
                            report,
                            run_completed: false,
                        },
                    );
                    report.set_item_outcomes(outcomes);
                }
                error
            };

            let outputs = match executed {
                Ok(outputs) => outputs,
                Err(e) => {
                    // The executor already wrote the `ERRORED` row on its way out.
                    rollback::on_run_failed(&run_ctx, &e, true).await;
                    return Err(with_item_outcomes(e));
                }
            };

            // Decision 5: post-pipeline teardown — `extract_dlt_fk_edges` stays
            // outside the executor.
            //
            // The teardown's own artifacts get ownership rows like everything else
            // the run wrote, so a sweep can reach them. It takes the run id from
            // the result because it runs outside the executor and never sees a
            // `TaskContext`.
            //
            // The watcher has already written `COMPLETED` by now, so a failure
            // here needs a further `ERRORED` row of its own — `on_run_failed`
            // appends one. Without it a swept run would be left looking complete
            // although its artifacts are gone.
            //
            // The document stage did not complete the DLT documents: their
            // foreign-key edges are written here, so `on_run_completed` marks
            // them only after this succeeded, and a failure here sweeps them
            // with everything else the run did not complete.
            let after_completion = async {
                let result = extract_cognify_outputs(outputs)?;
                extract_dlt_fk_edges(
                    &result.documents_for_dlt,
                    &result.chunks,
                    Arc::clone(&graph_db),
                    Arc::clone(&vector_db),
                    Arc::clone(&embedding_engine),
                    &*database,
                    LedgerIdentity::new(tenant_id, user_id, dataset_id, result.pipeline_run_id),
                    &effective_config,
                )
                .await?;
                Ok::<CognifyResult, CognifyError>(result)
            }
            .await;

            match after_completion {
                Ok(mut result) => {
                    rollback::on_run_completed(&run_ctx, &result.failures).await;
                    result.items = crate::pipeline::item_outcomes(
                        &input_ids,
                        &crate::pipeline::ItemOutcomeSets {
                            already_completed: &already_completed,
                            completed: &run_ctx.completed,
                            report: &result.failures,
                            run_completed: true,
                        },
                    );
                    Ok(result)
                }
                Err(e) => {
                    rollback::on_run_failed(&run_ctx, &e, false).await;
                    Err(with_item_outcomes(e))
                }
            }
        })
        .await
}

/// Write the `STARTED` / `COMPLETED` pair of a run that found every data item
/// already cognified, and return its run id.
///
/// The rows are what the executor's watcher writes for a run: the `STARTED`
/// row carries the run's `recovery_lock` when `ownership_dir` is set, as
/// every Python run does (`run_tasks.py:96`), and `COMPLETED` is `{}`; the
/// marker is removed once the pair is written. A failed `COMPLETED` write is a
/// failed run, as in the executor and in Python (`run_tasks.py`): the run is
/// closed with an `ERRORED` row and the error is returned (the marker stays
/// only if that write failed too, for startup recovery to retire the run). Nothing was
/// done in this run, so there is nothing to roll back.
async fn record_run_without_work(
    repo: &Arc<dyn PipelineRunRepository>,
    pipeline_name: &str,
    user_id: Option<Uuid>,
    tenant_id: Option<Uuid>,
    dataset_id: Uuid,
    ownership_dir: Option<&std::path::Path>,
) -> Result<Uuid, CognifyError> {
    use cognee_core::pipeline::{
        PipelineRunInfo, PipelineRunStatus as CoreStatus, PipelineWatcher,
    };
    use cognee_core::pipeline_run_registry::DbPipelineWatcher;

    let watcher = DbPipelineWatcher::new(Arc::clone(repo));
    let mut ownership = ownership_dir.map(cognee_core::RunOwnership::acquire);
    let now = chrono::Utc::now();
    let mut run = PipelineRunInfo {
        run_id: Uuid::new_v4(),
        pipeline_id: cognee_core::pipeline::deterministic_pipeline_id(
            Some(pipeline_name),
            user_id,
            Some(dataset_id),
        )
        .unwrap_or_else(Uuid::new_v4),
        pipeline_name: pipeline_name.to_string(),
        user_id,
        tenant_id,
        dataset_id: Some(dataset_id),
        status: CoreStatus::Started,
        started_at: now,
        completed_at: None,
        recovery_lock: ownership
            .as_ref()
            .and_then(cognee_core::RunOwnership::token),
    };
    watcher.on_pipeline_run_started(&run).await;
    run.status = CoreStatus::Completed;
    run.completed_at = Some(chrono::Utc::now());
    let completed = watcher.on_pipeline_run_completed(&run, 0).await;
    let outcome = match completed {
        Ok(()) => Ok(run.run_id),
        Err(e) => {
            run.status = CoreStatus::Errored;
            watcher.on_pipeline_run_errored(&run, &e.0).await;
            Err(CognifyError::Execute(format!(
                "the run's COMPLETED record could not be written: {e}"
            )))
        }
    };
    if let Some(ownership) = ownership.as_mut()
        && !watcher.terminal_write_failed()
    {
        ownership.mark_closed();
    }
    outcome
}

/// Recover the typed [`CognifyError`] a failing task returned.
///
/// [`cognee_core::pipeline::ExecutionError::TaskFailed`] keeps the task's error
/// boxed rather than stringified, so the structured
/// [`CognifyError::RunFailed`] a stage produced — with its failure report —
/// survives the trip through the executor. Flattening it to
/// [`CognifyError::Execute`] the way this call used to is what made a collected
/// failure indistinguishable from any other error string.
///
/// Every other variant — [`cognee_core::pipeline::ExecutionError::Cancelled`]
/// included — flattens to [`CognifyError::Execute`] on purpose. The policy
/// layer is then handed an error with no shape to branch on, which is what
/// makes a cancelled run sweep like any other failed one (the deliberate
/// divergence from Python documented in [`crate::rollback`]).
pub(crate) fn unwrap_execution_error(e: cognee_core::pipeline::ExecutionError) -> CognifyError {
    match e {
        cognee_core::pipeline::ExecutionError::TaskFailed { source, .. } => {
            match source.downcast::<CognifyError>() {
                Ok(typed) => *typed,
                Err(other) => CognifyError::Execute(other.to_string()),
            }
        }
        other => CognifyError::Execute(other.to_string()),
    }
}

// ---------------------------------------------------------------------------
// Output extraction (Decision 9)
// ---------------------------------------------------------------------------

/// Downcast the executor's [`Arc<dyn Value>`] outputs back to the concrete
/// [`CognifyResult`] the convenience function promises.
///
/// Returns [`CognifyError::OutputTypeMismatch`] when the downcast fails — a
/// programmer error indicating the pipeline's last task does not emit
/// `CognifyResult`. Mirrors `cognee_ingestion::pipeline::extract_data_outputs`
/// (LIB-06-01).
fn extract_cognify_outputs(outputs: Vec<Arc<dyn Value>>) -> Result<CognifyResult, CognifyError> {
    let mut first = outputs
        .into_iter()
        .next()
        .ok_or(CognifyError::OutputTypeMismatch {
            expected: "CognifyResult",
            actual: "empty",
        })?;

    // Move the result out of the `Arc` when this is the last handle to it —
    // the executor drops its own before returning — instead of deep-cloning
    // the entire corpus payload (chunks, entities, edges, summaries and every
    // embedding) one more time on the way out (SDK-507). `CognifyResult::empty`
    // is the natural vacated value; it allocates nothing.
    //
    // Falls through to the clone below when the `Arc` is still shared, so the
    // observable result is the same either way.
    if let Some(value) = Arc::get_mut(&mut first)
        && let Some(result) = value.as_any_mut().downcast_mut::<CognifyResult>()
    {
        return Ok(std::mem::replace(result, CognifyResult::empty()));
    }

    // Explicit deref through `Arc` to reach the inner `dyn Value`, then call
    // `as_any` via vtable dispatch — without this, method resolution would
    // pick the blanket `<Arc<dyn Value> as Value>::as_any()` which downcasts
    // to `Arc<dyn Value>` and never to `CognifyResult`.
    (*first)
        .as_any()
        .downcast_ref::<CognifyResult>()
        .cloned()
        .ok_or(CognifyError::OutputTypeMismatch {
            expected: "CognifyResult",
            actual: "unknown",
        })
}

// ---------------------------------------------------------------------------
// Internal helpers
// ---------------------------------------------------------------------------

// ── Provenance helpers ──────────────────────────────────────────────────────

/// Deterministic provenance node ID, matching Python's:
/// `uuid5(NAMESPACE_OID, str(tenant_id) + str(user_id) + str(dataset_id) + str(data_id) + str(node_id))`
///
/// When `tenant_id` is `None`, Python's `str(None)` produces `"None"`.
pub(crate) fn provenance_node_id(
    tenant_id: Option<Uuid>,
    user_id: Uuid,
    dataset_id: Uuid,
    data_id: Uuid,
    node_id: Uuid,
) -> Uuid {
    cognee_database::provenance_ids::provenance_node_id(
        tenant_id, user_id, dataset_id, data_id, node_id,
    )
}

/// Deterministic provenance edge ID:
/// `uuid5(NAMESPACE_OID, str(tenant_id) + str(user_id) + str(dataset_id) + str(data_id) + str(source_id) + str(edge_text) + str(target_id))`
///
/// **Deliberate divergence from Python.** `upsert_edges.py:47-56` omits
/// `data_id`, so one edge has exactly one row there and
/// `on_conflict_do_nothing` lets the first writer keep it — an edge produced by
/// two files is attributed to one of them. Folding `data_id` in, the way
/// [`provenance_node_id`] already does, lets several rows for one edge coexist
/// instead of colliding on the primary key, which is what makes an edge
/// removable only when its *last* owning file goes. Two consequences, both
/// accepted:
///
/// - On a database the two SDKs share, Rust's ids stop colliding with
///   Python's. The old formula *was* Python's, byte for byte, so both SDKs
///   wrote the same primary key for one edge and whichever ran last silently
///   took ownership; with `data_id` folded in the two sets of rows coexist and
///   each side keeps its own ownership record. What that does not buy is
///   mutual protection: the exclusivity check correlates on `slug`, and the
///   slug formulas differ — Rust hashes [`triplet_slug`]'s
///   `source + edge_text + target`, Python's `generate_edge_id` hashes the
///   sanitized edge text alone, with no node ids — so a Python row is
///   invisible to Rust's `NOT EXISTS` and vice versa. That gap predates this
///   change and is issue #156's territory; nothing here widens it.
/// - Re-cognifying a dataset processed before this change writes new rows
///   rather than updating the old ones, which keep their `data_id` and go on
///   protecting the artifact until the dataset is deleted. Over-protection, not
///   loss; rewriting the historical ids would need every past run's producer
///   set, which nothing records.
///
/// When `tenant_id` is `None`, Python's `str(None)` produces `"None"`.
fn provenance_edge_id(
    tenant_id: Option<Uuid>,
    user_id: Uuid,
    dataset_id: Uuid,
    data_id: Uuid,
    source_id: Uuid,
    edge_text: &str,
    target_id: Uuid,
) -> Uuid {
    cognee_database::provenance_ids::provenance_edge_id(
        tenant_id, user_id, dataset_id, data_id, source_id, edge_text, target_id,
    )
}

/// The data items behind a set of producing chunks, in first-seen order.
///
/// Deduplicated: two chunks of the same file are two producers but one data
/// item, and the row id formulas would then mint the same primary key twice in
/// one batch. `upsert_nodes_on` / `upsert_edges_on` only collapse duplicates
/// *within* a `PROVENANCE_INSERT_BATCH` chunk, so relying on them would be a
/// latent bug at scale.
fn producing_data_ids(chunk_ids: &[Uuid], chunk_data_map: &HashMap<Uuid, Uuid>) -> Vec<Uuid> {
    let mut data_ids: Vec<Uuid> = Vec::new();
    for chunk_id in chunk_ids {
        if let Some(data_id) = chunk_data_map.get(chunk_id).copied()
            && !data_ids.contains(&data_id)
        {
            data_ids.push(data_id);
        }
    }
    data_ids
}

/// Deterministic edge slug, matching Python's `generate_edge_id`:
/// `uuid5(NAMESPACE_OID, edge_text.lower().replace(" ", "_").replace("'", ""))`
fn edge_slug(edge_text: &str) -> Uuid {
    let normalized = edge_text.to_lowercase().replace(' ', "_").replace('\'', "");
    Uuid::new_v5(&Uuid::NAMESPACE_OID, normalized.as_bytes())
}

/// Deterministic triplet slug, matching `Triplet::new`.
fn triplet_slug(source_id: Uuid, relationship_name: &str, target_id: Uuid) -> Uuid {
    cognee_database::provenance_ids::triplet_slug(source_id, relationship_name, target_id)
}

/// Map each chunk to the data item it came from, for tracing an artifact's
/// provenance back to the originating `Data` record.
pub(crate) fn chunk_document_map(chunks: &[DocumentChunk]) -> HashMap<Uuid, Uuid> {
    chunks.iter().map(|c| (c.base.id, c.document_id)).collect()
}

/// The chunk stamped on an entity's metadata (`chunk_id`), if any.
fn stamped_chunk(entity: &cognee_models::Entity) -> Option<Uuid> {
    entity
        .base
        .get_metadata("chunk_id")
        .and_then(|v| v.as_str())
        .and_then(|s| Uuid::parse_str(s).ok())
}

/// Map each entity to the data item of the chunk stamped on its metadata.
///
/// `stamp_documents` is the chunk → data-item map the stamp is looked up in:
/// the run's when the run is saved one document per group (SDK-1694 O4b), so
/// an entity an earlier document's ontology lookup brought in resolves to that
/// document in a later group too, exactly as when the run is saved as one
/// group.
///
/// Only used as the fallback attribution for edges whose producer set is empty.
fn entity_document_map(
    entities: &[GraphNodePair],
    stamp_documents: &HashMap<Uuid, Uuid>,
) -> HashMap<Uuid, Uuid> {
    entities
        .iter()
        .filter_map(|pair| {
            stamped_chunk(&pair.entity)
                .and_then(|chunk_id| stamp_documents.get(&chunk_id).copied())
                .map(|data_id| (pair.entity.base.id, data_id))
        })
        .collect()
}

/// Ownership rows for the extracted entities.
///
/// One row per data item that produced this entity. A merged entity is created
/// once but claimed by every file whose chunks yielded it, and
/// `get_unique_nodes_for_data` only spares a slug that another owner's row
/// claims (another `data_id` in the dataset, or in one shared store any other
/// dataset: `ClaimantScope`) — so a single row lets deleting one file sweep an
/// entity the others still reference. Deduplicated because two chunks of the same file are
/// two producers but one `data_id`, and [`provenance_node_id`] would then mint
/// the same primary key twice in one batch.
fn entity_provenance_rows(
    id: LedgerIdentity,
    entities: &[GraphNodePair],
    chunk_data_map: &HashMap<Uuid, Uuid>,
    // Where an entity's `chunk_id` stamp is looked up (see
    // `entity_document_map`).
    stamp_documents: &HashMap<Uuid, Uuid>,
    producers: &ArtifactProducers,
    // The entities that own a new relationship edge in this write (see
    // `StoredNode::stored_node_owning`).
    relation_sources: &HashSet<Uuid>,
) -> Vec<cognee_database::GraphNode> {
    let mut rows = Vec::new();

    for pair in entities {
        let entity = &pair.entity;

        let entity_id = entity.base.id;
        let mut data_ids = producing_data_ids(producers.entity_chunks(entity_id), chunk_data_map);
        // The documents whose ontology lookup brought the entity in, without
        // extracting it (SDK-1694 O5a): Python's walk of such a document
        // reaches the entity and `upsert_nodes` stamps its `data_id`. Each
        // gets its own row, whether or not an earlier document (or unit)
        // extracted the entity, so deleting the extractor keeps an entity a
        // looking-up document still reaches, and the looking-up document's
        // `is_a` and EntityType rows never name an entity it has no row for
        // (SDK-1694 O6).
        for data_id in
            producing_data_ids(producers.ontology_entity_chunks(entity_id), chunk_data_map)
        {
            if !data_ids.contains(&data_id) {
                data_ids.push(data_id);
            }
        }
        if data_ids.is_empty() {
            // Callers that hand us a `SummarizedData` they built themselves
            // carry no producer set: fall back to the single `chunk_id`
            // stamp, then to nil. The stamp is looked up run-wide
            // (`stamp_documents`), so a per-document group gets the row one
            // group would (SDK-1694 O4b).
            //
            // No other entity gets a nil row any more. Until O6 an entity
            // first seen through the ontology alone kept one beside its
            // documents' rows, the guard that kept every data-scoped delete
            // from removing it; it is now removed with the last document that
            // extracted it or looked it up, as in Python. A nil row is still
            // a claim, so one a database written before then holds keeps the
            // entity.
            let fallback = stamped_chunk(entity)
                .and_then(|chunk_id| stamp_documents.get(&chunk_id).copied())
                .unwrap_or(Uuid::nil());
            data_ids.push(fallback);
        }

        rows.extend(data_ids.into_iter().map(|data_id| {
            entity_ledger_row(id, entity, data_id, relation_sources.contains(&entity_id))
        }));
    }

    rows
}

/// The ownership row of `entity` for the data item `data_id`. Its `attributes`
/// serialize the entity as it is now: a per-document writer rewrites the rows of
/// earlier documents through it when a later one changes the entity.
///
/// `owns_relations`: whether the entity owns a new relationship edge in the
/// write, as its graph node is stored ([`StoredNode::stored_node_owning`]).
pub(crate) fn entity_ledger_row(
    id: LedgerIdentity,
    entity: &cognee_models::Entity,
    data_id: Uuid,
    owns_relations: bool,
) -> cognee_database::GraphNode {
    let indexed_fields = entity
        .base
        .get_metadata("index_fields")
        .cloned()
        .unwrap_or(json!(["name"]));
    let label = if entity.name.is_empty() {
        entity.base.id.to_string()
    } else {
        entity.name.clone()
    };
    cognee_database::GraphNode {
        id: provenance_node_id(
            id.tenant_id,
            id.user_id,
            id.dataset_id,
            data_id,
            entity.base.id,
        ),
        slug: entity.base.id,
        user_id: id.user_id,
        data_id,
        dataset_id: id.dataset_id,
        pipeline_run_id: id.pipeline_run_id,
        label: Some(label),
        node_type: entity.base.data_type.clone(),
        indexed_fields,
        attributes: entity.stored_node_owning(owns_relations).ok(),
        created_at: Utc::now(),
    }
}

/// Ownership rows for the Timestamp nodes graph extraction produced: one per
/// data item that named the time, exactly as [`entity_provenance_rows`] does
/// for a merged entity, so deleting one file never takes a Timestamp another
/// file still dates a fact with. `indexed_fields` is empty — Timestamps are
/// not embedded, so deletion issues no vector delete for them.
fn timestamp_provenance_rows(
    id: LedgerIdentity,
    timestamps: &[TimestampNode],
    chunk_data_map: &HashMap<Uuid, Uuid>,
    producers: &ArtifactProducers,
) -> Vec<cognee_database::GraphNode> {
    let mut rows = Vec::new();
    for node in timestamps {
        let timestamp = &node.timestamp;
        let mut data_ids =
            producing_data_ids(producers.entity_chunks(timestamp.base.id), chunk_data_map);
        if data_ids.is_empty() {
            data_ids.push(Uuid::nil());
        }
        for data_id in data_ids {
            rows.push(cognee_database::GraphNode {
                id: provenance_node_id(
                    id.tenant_id,
                    id.user_id,
                    id.dataset_id,
                    data_id,
                    timestamp.base.id,
                ),
                slug: timestamp.base.id,
                user_id: id.user_id,
                data_id,
                dataset_id: id.dataset_id,
                pipeline_run_id: id.pipeline_run_id,
                label: Some(timestamp.name.clone()),
                node_type: timestamp.base.data_type.clone(),
                indexed_fields: json!([]),
                attributes: timestamp.stored_node().ok(),
                created_at: Utc::now(),
            });
        }
    }
    rows
}

/// The owners of each entity whose types no producer set names, for its types
/// and `is_a` edges: the `data_id`s of its ownership rows.
///
/// That is an entity no chunk of the group extracted or looked up (its rows
/// are the fallback ones [`entity_provenance_rows`] gave it: its `chunk_id`
/// stamp's document, else nil), or any entity when graph building did not
/// record the producer set (a hand-built `SummarizedData`). Every other entity's types
/// and `is_a` edges have producers of their own, and only those count: a
/// group that saves one document of a run holds the run's merged copy of every
/// entity it touches, with the types other documents declared too.
fn unproduced_entity_owners(
    entity_rows: &[cognee_database::GraphNode],
    producers: &ArtifactProducers,
) -> HashMap<Uuid, Vec<Uuid>> {
    let mut owners: HashMap<Uuid, Vec<Uuid>> = HashMap::new();
    for row in entity_rows.iter().filter(|row| {
        !producers.is_recorded()
            || (producers.entity_chunks(row.slug).is_empty()
                && producers.ontology_entity_chunks(row.slug).is_empty())
    }) {
        let data_ids = owners.entry(row.slug).or_default();
        if !data_ids.contains(&row.data_id) {
            data_ids.push(row.data_id);
        }
    }
    owners
}

/// Each entity's documents in this group: the `data_id`s of its ownership
/// rows, nil rows left out.
fn group_entity_owners(entity_rows: &[cognee_database::GraphNode]) -> HashMap<Uuid, Vec<Uuid>> {
    let mut owners: HashMap<Uuid, Vec<Uuid>> = HashMap::new();
    for row in entity_rows.iter().filter(|row| !row.data_id.is_nil()) {
        let data_ids = owners.entry(row.slug).or_default();
        if !data_ids.contains(&row.data_id) {
            data_ids.push(row.data_id);
        }
    }
    owners
}

/// The documents that own each EntityType of `entities` in this group, in
/// first-seen type order: one ledger row each (SDK-1694 O5a; the only rows
/// since O6).
///
/// Every document of the group that declared some entity with the type (O1's
/// producer sets), as Python's `upsert_nodes` stamps the ctx `data_id` on every
/// node a document's walk reaches, EntityTypes included. A type of an entity
/// no producer set names (a hand-built `SummarizedData`) goes to that
/// entity's fallback owners instead ([`unproduced_entity_owners`]), the nil
/// `data_id` among them. A type no document of the group declared, and no
/// such entity carries, gets no row here: another group's document declared
/// it, and that group's rows hold it — unless this group is the one that
/// writes the type's graph node (`first_written`) and its producer set names
/// the type nowhere: its declaring document's save failed before its rows
/// (SDK-1694 O6 review), and the run's merged entity carried the type into
/// this group. The type then goes to the
/// documents of the group's entities that carry it, so no graph node is left
/// without a ledger row (before O6 its nil row was that row).
pub(crate) fn entity_type_owners(
    entities: &[GraphNodePair],
    entity_rows: &[cognee_database::GraphNode],
    producers: &ArtifactProducers,
    chunk_data_map: &HashMap<Uuid, Uuid>,
    first_written: &HashSet<Uuid>,
) -> Vec<(Uuid, Vec<Uuid>)> {
    let unproduced = unproduced_entity_owners(entity_rows, producers);
    let group_owners = group_entity_owners(entity_rows);
    let mut order: Vec<Uuid> = Vec::new();
    let mut typed: HashMap<Uuid, Vec<Uuid>> = HashMap::new();
    for pair in entities {
        for entity_type in pair.entity_types() {
            let type_id = entity_type.base.id;
            if !typed.contains_key(&type_id) {
                order.push(type_id);
            }
            typed.entry(type_id).or_default().push(pair.entity.base.id);
        }
    }
    order
        .into_iter()
        .map(|type_id| {
            let mut data_ids = producing_data_ids(producers.type_chunks(type_id), chunk_data_map);
            if data_ids.is_empty() {
                for entity_id in typed.get(&type_id).into_iter().flatten() {
                    for data_id in unproduced.get(entity_id).into_iter().flatten() {
                        if !data_ids.contains(data_id) {
                            data_ids.push(*data_id);
                        }
                    }
                }
            }
            // Only a type the producer set names nowhere: one it names under
            // another group's chunk (a whole run split into groups) is that
            // group's.
            if data_ids.is_empty()
                && first_written.contains(&type_id)
                && producers.type_chunks(type_id).is_empty()
            {
                for entity_id in typed.get(&type_id).into_iter().flatten() {
                    for data_id in group_owners.get(entity_id).into_iter().flatten() {
                        if !data_ids.contains(data_id) {
                            data_ids.push(*data_id);
                        }
                    }
                }
            }
            (type_id, data_ids)
        })
        .collect()
}

/// Which documents a group's ownership rows give each endpoint an edge can
/// name: its entities and its EntityTypes, from their rows.
struct EndpointOwners {
    owners: HashMap<Uuid, HashSet<Uuid>>,
}

impl EndpointOwners {
    fn new(entity_rows: &[cognee_database::GraphNode], type_owners: &[(Uuid, Vec<Uuid>)]) -> Self {
        let mut owners: HashMap<Uuid, HashSet<Uuid>> = HashMap::new();
        for row in entity_rows {
            owners.entry(row.slug).or_default().insert(row.data_id);
        }
        for (type_id, data_ids) in type_owners {
            owners
                .entry(*type_id)
                .or_default()
                .extend(data_ids.iter().copied());
        }
        Self { owners }
    }

    /// Whether `data_id` has an ownership row for the endpoint `id`, or the
    /// endpoint's only row is a nil one, which claims it for every document.
    fn owns(&self, id: Uuid, data_id: Uuid) -> bool {
        self.owners.get(&id).is_some_and(|data_ids| {
            data_ids.contains(&data_id) || (data_ids.len() == 1 && data_ids.contains(&Uuid::nil()))
        })
    }
}

/// Ownership rows for the semantic edges produced by graph extraction.
///
/// One row per data item that produced the edge — the same one-to-many relation
/// the entity rows carry, so an edge is swept only when its LAST owning file
/// goes. The row *identity* carries `data_id` ([`provenance_edge_id`]), which is
/// what lets several rows for one edge coexist instead of colliding on the
/// primary key; the rows share a `slug` ([`triplet_slug`]), which is what
/// `get_unique_edges_for_data` compares, so each row claims the edge on behalf
/// of its own file. Without this, an edge between entities merged from two
/// different files resolved to nil — and `get_unique_edges_for_data` never
/// selects a nil row, so the edge's EdgeType/Triplet vectors outlived every file
/// that produced them.
///
/// Divergence from Python, deliberate: `upsert_edges.py` omits `data_id` from
/// the row id and keeps exactly one row per edge, which `on_conflict_do_nothing`
/// leaves with its first writer. See the note on [`provenance_edge_id`].
fn semantic_edge_provenance_rows(
    id: LedgerIdentity,
    edges: &[GraphEdgePair],
    chunk_data_map: &HashMap<Uuid, Uuid>,
    entity_data_map: &HashMap<Uuid, Uuid>,
    producers: &ArtifactProducers,
    endpoints: &EndpointOwners,
    edge_updated_at: &str,
) -> Vec<cognee_database::GraphEdge> {
    let mut rows = Vec::new();

    for edge_pair in edges {
        let attributes = semantic_edge_attributes(edge_pair, edge_updated_at);
        let edge_text = if edge_pair.relationship_name == "contains" {
            edge_pair
                .properties
                .get("edge_text")
                .cloned()
                .unwrap_or_else(|| edge_pair.relationship_name.clone())
        } else {
            edge_pair.relationship_name.clone()
        };
        // Strip NUL bytes *before* deriving the id and slug, not after. Python's
        // `upsert_edges` (`cognee/modules/graph/methods/upsert_edges.py:41-66`)
        // feeds `sanitized_edge_text` into both its uuid5 and `generate_edge_id`,
        // so deriving from the raw text here would hand a NUL-bearing edge a
        // different deterministic id than the Python SDK produces for the same
        // input. The relational conversion sanitizes again on the way out; this
        // is about what the hash sees.
        let edge_text = sanitize_string(edge_text);

        let key = edge_pair.dedup_key();
        let mut data_ids = producing_data_ids(producers.edge_chunks(&key), chunk_data_map);
        // The documents whose ontology lookup brought the edge in (SDK-1694
        // O5a): Python attaches an ontology edge to the data points of the
        // document being processed, so `upsert_edges` stamps that `data_id`.
        //
        // Only a document that owns both endpoints gets one: a row of a
        // document without an ownership row for an endpoint entity would keep
        // claiming the edge's `EdgeType` text after the endpoint, and with it
        // the graph edge, left with another document's delete.
        //
        // A delete does not remove an ontology edge through these rows while
        // both endpoints stay: a pre-O5a store's single heuristic row looks
        // the same (`cognee_delete::written_per_document`, SDK-1565 S4).
        let ontology_documents =
            producing_data_ids(producers.ontology_edge_chunks(&key), chunk_data_map);
        let add_ontology_documents = |data_ids: &mut Vec<Uuid>| {
            for data_id in &ontology_documents {
                if endpoints.owns(edge_pair.source_entity_id, *data_id)
                    && endpoints.owns(edge_pair.target_entity_id, *data_id)
                    && !data_ids.contains(data_id)
                {
                    data_ids.push(*data_id);
                }
            }
        };
        // Also for an edge the graph already held, which this run only
        // claims: an existing ontology edge got no row before O5a; now every
        // document whose lookup produced it claims it, as an extracted one is.
        add_ontology_documents(&mut data_ids);
        if data_ids.is_empty() {
            // No chunk extracted the edge and no looking-up document owns both
            // its endpoints (a hand-built `SummarizedData`, or an ontology
            // edge whose endpoints came from elsewhere): the row it always
            // had, from the both-endpoints-agree heuristic, then nil. Until
            // SDK-1694 O6 an ontology edge kept that row beside its looking-up
            // documents' rows, which made it a claim no delete took; it is now
            // left only when no document is known to have produced the edge.
            let source_data_id = entity_data_map.get(&edge_pair.source_entity_id).copied();
            let target_data_id = entity_data_map.get(&edge_pair.target_entity_id).copied();
            let fallback = match (source_data_id, target_data_id) {
                (Some(source), Some(target)) if source == target => source,
                _ => Uuid::nil(),
            };
            data_ids.push(fallback);
        }

        // `slug`, endpoints, `relationship_name`, `label` and `attributes` are
        // identical across the group; only `id` and `data_id` differ.
        for data_id in data_ids {
            rows.push(cognee_database::GraphEdge {
                id: provenance_edge_id(
                    id.tenant_id,
                    id.user_id,
                    id.dataset_id,
                    data_id,
                    edge_pair.source_entity_id,
                    &edge_text,
                    edge_pair.target_entity_id,
                ),
                slug: triplet_slug(
                    edge_pair.source_entity_id,
                    &edge_text,
                    edge_pair.target_entity_id,
                ),
                user_id: id.user_id,
                data_id,
                dataset_id: id.dataset_id,
                pipeline_run_id: id.pipeline_run_id,
                source_node_id: edge_pair.source_entity_id,
                destination_node_id: edge_pair.target_entity_id,
                relationship_name: edge_text.clone(),
                label: Some(edge_pair.relationship_name.clone()),
                attributes: attributes.clone(),
                created_at: Utc::now(),
            });
        }
    }

    rows
}

/// A semantic (extracted or ontology) edge as the graph stores it: its string
/// properties as JSON, with the default properties every stored edge carries
/// ([`cognee_graph::ensure_default_edge_properties`]). `updated_at` is the
/// value the batch stamps (see [`cognee_graph::edge_updated_at_now`]).
pub(crate) fn semantic_edge_data(edge_pair: &GraphEdgePair, updated_at: &str) -> EdgeData {
    let mut edge: EdgeData = (
        edge_pair.source_entity_id.to_string(),
        edge_pair.target_entity_id.to_string(),
        edge_pair.relationship_name.clone(),
        edge_pair
            .properties
            .iter()
            .map(|(key, value)| {
                (
                    Cow::Owned(key.clone()),
                    serde_json::Value::String(value.clone()),
                )
            })
            .collect(),
    );
    cognee_graph::ensure_default_edge_properties(std::slice::from_mut(&mut edge), updated_at);
    edge
}

/// The `attributes` of a semantic edge's ledger rows: the properties its graph
/// copy carries ([`semantic_edge_data`], as Python's `upsert_edges` stores
/// `edge[3]`), plus, on an ontology edge, the ledger-only
/// `ontology_valid: "true"` marker the delete reads
/// ([`GraphEdgePair::ontology`]).
fn semantic_edge_attributes(
    edge_pair: &GraphEdgePair,
    updated_at: &str,
) -> Option<serde_json::Value> {
    let (_, _, _, properties) = semantic_edge_data(edge_pair, updated_at);
    let mut attributes: serde_json::Map<String, serde_json::Value> = properties
        .into_iter()
        .map(|(key, value)| (key.into_owned(), value))
        .collect();
    if edge_pair.ontology {
        attributes.insert(
            crate::graph_integration::ONTOLOGY_EDGE_LEDGER_MARKER.to_string(),
            serde_json::Value::String("true".to_string()),
        );
    }
    Some(serde_json::Value::Object(attributes))
}

/// The extracted chunk graphs grouped into Python's units, in input order.
///
/// `chunks` is every chunk of the data items being built, DLT rows included,
/// and a chunk's block is its position among all of them divided by
/// `chunks_per_batch`. That is how the custom-schema walk
/// ([`store_dynamic_graphs`]) counts, so both paths cut a data item in the
/// same places. It only matters for a data item that mixes DLT rows and text
/// chunks, which Python never builds into one graph: there a DLT manifest
/// takes its own route (`cognify.py:599`, `get_dlt_tasks`).
fn graph_units(
    chunks: &[DocumentChunk],
    chunks_per_batch: usize,
    graphs: Vec<(Uuid, KnowledgeGraph)>,
) -> Vec<Vec<(Uuid, KnowledgeGraph)>> {
    let document_of: HashMap<Uuid, Uuid> = chunks
        .iter()
        .map(|chunk| (chunk.base.id, chunk.document_id))
        .collect();
    extraction_units(
        chunks,
        chunks_per_batch,
        graphs.into_iter().map(|(chunk_id, graph)| {
            // Every graph comes from one of `chunks`; an unknown one would
            // group under the nil data item, alone.
            let data_id = document_of.get(&chunk_id).copied().unwrap_or_default();
            (data_id, chunk_id, (chunk_id, graph))
        }),
    )
}

/// The storage walk of every runtime custom graph, in `graphs` order.
///
/// Python runs the pipeline once per data item and calls `add_data_points`
/// once per `chunks_per_batch` chunks of it, sharing node and edge claims
/// across that call only. The graphs are grouped the same way, by data item
/// and by their chunk's position within it, and each group is walked with one
/// shared claim set (see [`store_dynamic_graph_batch`]).
pub(crate) fn store_dynamic_graphs(
    graphs: &[AttributedDynamicGraph],
    chunks: &[DocumentChunk],
    config: &CognifyConfig,
) -> Vec<StoredDynamicGraph> {
    let groups = extraction_units(
        chunks,
        config.chunks_per_batch,
        graphs
            .iter()
            .enumerate()
            .map(|(index, attributed)| (attributed.data_id, attributed.chunk_id, index)),
    );
    let attachment = config.chunk_attachment.unwrap_or(ChunkAttachment::Direct);
    let mut stored = vec![
        StoredDynamicGraph {
            nodes: Vec::new(),
            relationships: Vec::new(),
        };
        graphs.len()
    ];
    for members in groups {
        let walked = store_dynamic_graph_batch(
            members.iter().map(|index| &graphs[*index].graph),
            attachment,
        );
        for (index, graph) in members.into_iter().zip(walked) {
            stored[index] = graph;
        }
    }
    stored
}

/// The ownership rows of the runtime custom graphs, which the persistence layer
/// writes before either artifact store sees them.
///
/// `stored` is each graph's storage walk, in `graphs` order. Every edge row
/// carries the edge's properties as `attributes` — above all the `edge_text`
/// stamped on it, which is what cognify keyed the edge's `EdgeType` point on
/// and what the delete path and the run sweep re-derive that point's id from
/// (`cognee_delete::edge_retrieval_text`). The rows otherwise follow Python's
/// `upsert_edges.py`: a field edge is keyed and labelled on its field name, a
/// chunk's `contains` row on its `edge_text`, as [`provenance_rows`] keys
/// the structural one, so both rows for one edge agree on their text.
pub(crate) fn dynamic_graph_ownership_rows(
    id: LedgerIdentity,
    graphs: &[AttributedDynamicGraph],
    stored: &[StoredDynamicGraph],
    chunks: &[DocumentChunk],
    structural_edges: &[EdgeData],
    // The custom field edges the persistence layer writes, already stamped.
    dynamic_edges: &[EdgeData],
) -> (
    Vec<cognee_database::GraphNode>,
    Vec<cognee_database::GraphEdge>,
) {
    let properties_by_edge =
        |edges: &[EdgeData]| -> HashMap<(String, String, String), serde_json::Value> {
            edges
                .iter()
                .filter_map(|(source, target, relationship, properties)| {
                    Some((
                        (source.clone(), target.clone(), relationship.clone()),
                        edge_attributes(properties)?,
                    ))
                })
                .collect()
        };
    let contains_properties = properties_by_edge(structural_edges);
    let field_properties = properties_by_edge(dynamic_edges);
    let edge_text = |attributes: Option<&serde_json::Value>| {
        attributes
            .and_then(|attributes| attributes.get("edge_text"))
            .and_then(serde_json::Value::as_str)
            .map(|text| sanitize_string(text.to_string()))
    };
    let mut nodes = Vec::new();
    let mut edges = Vec::new();
    for (attributed, stored) in graphs.iter().zip(stored) {
        for node in &stored.nodes {
            // Python `upsert_nodes`: the node's `label`, else its `name`,
            // else its id.
            let label = ["label", "name"]
                .iter()
                .find_map(|field| node.properties.get(*field)?.as_str())
                .map(str::to_string)
                .unwrap_or_else(|| node.base.id.to_string());
            nodes.push(cognee_database::GraphNode {
                id: provenance_node_id(
                    id.tenant_id,
                    id.user_id,
                    id.dataset_id,
                    attributed.data_id,
                    node.base.id,
                ),
                slug: node.base.id,
                user_id: id.user_id,
                data_id: attributed.data_id,
                dataset_id: id.dataset_id,
                pipeline_run_id: id.pipeline_run_id,
                label: Some(label),
                node_type: node.base.data_type.clone(),
                indexed_fields: json!(node.index_fields),
                attributes: Some(node.to_graph_value()),
                created_at: Utc::now(),
            });
        }
        for relationship in &stored.relationships {
            // Python's `upsert_edges` keys and labels a non-`contains` edge on
            // its relationship name; `edge_text` rides in the attributes.
            let field = sanitize_string(relationship.field_name.clone());
            let attributes = field_properties
                .get(&(
                    relationship.source.to_string(),
                    relationship.target.to_string(),
                    relationship.field_name.clone(),
                ))
                .cloned();
            edges.push(cognee_database::GraphEdge {
                id: provenance_edge_id(
                    id.tenant_id,
                    id.user_id,
                    id.dataset_id,
                    attributed.data_id,
                    relationship.source,
                    &field,
                    relationship.target,
                ),
                slug: triplet_slug(relationship.source, &field, relationship.target),
                user_id: id.user_id,
                data_id: attributed.data_id,
                dataset_id: id.dataset_id,
                pipeline_run_id: id.pipeline_run_id,
                source_node_id: relationship.source,
                destination_node_id: relationship.target,
                relationship_name: field.clone(),
                label: Some(field),
                attributes,
                created_at: Utc::now(),
            });
        }
        if let Some(chunk) = chunks
            .iter()
            .find(|chunk| chunk.base.id == attributed.chunk_id)
        {
            let chunk_id = chunk.base.id.to_string();
            for target in chunk
                .contains
                .iter()
                .filter_map(serde_json::Value::as_str)
                .filter_map(|target| Uuid::parse_str(target).ok())
            {
                let attributes = contains_properties
                    .get(&(chunk_id.clone(), target.to_string(), "contains".to_string()))
                    .cloned();
                let (row_text, label) = match edge_text(attributes.as_ref()) {
                    Some(text) => (text, Some("contains".to_string())),
                    None => ("contains".to_string(), None),
                };
                edges.push(cognee_database::GraphEdge {
                    id: provenance_edge_id(
                        id.tenant_id,
                        id.user_id,
                        id.dataset_id,
                        attributed.data_id,
                        chunk.base.id,
                        &row_text,
                        target,
                    ),
                    slug: triplet_slug(chunk.base.id, "contains", target),
                    user_id: id.user_id,
                    data_id: attributed.data_id,
                    dataset_id: id.dataset_id,
                    pipeline_run_id: id.pipeline_run_id,
                    source_node_id: chunk.base.id,
                    destination_node_id: target,
                    relationship_name: row_text,
                    label,
                    attributes,
                    created_at: Utc::now(),
                });
            }
        }
    }
    (nodes, edges)
}

/// The ownership rows of the extraction artifacts: the entities, the Timestamp
/// nodes, the semantic edges and the claimed existing edges.
///
/// The entity and semantic-edge rows are also among the ones
/// [`provenance_rows`] builds, with the same deterministic ids; the
/// persistence layer writes each row once. `pipeline_run_id` is deliberately
/// absent from the `ON CONFLICT` update list, so the first run to claim an
/// artifact keeps it.
///
/// The Timestamp and `claimed_existing_edges` rows are built only here. The
/// claimed edges are never written to the graph, because re-writing them is
/// exactly what the extraction dedup filter exists to prevent — but their
/// ownership rows are what keeps an earlier file's deletion from taking a
/// still-referenced edge with it.
#[allow(clippy::too_many_arguments)]
pub(crate) fn extraction_ownership_rows(
    id: LedgerIdentity,
    chunks: &[DocumentChunk],
    entities: &[GraphNodePair],
    edges: &[GraphEdgePair],
    // Edges this run produced that the extraction dedup filter kept out of
    // `edges` because an earlier run had already written them to the graph.
    // They are ownership-only: rows here, no graph or vector write anywhere.
    claimed_existing_edges: &[GraphEdgePair],
    timestamps: &[TimestampNode],
    producers: &ArtifactProducers,
    // The run's chunk → data-item map, when the run is saved one document per
    // group: where an entity's `chunk_id` stamp is looked up. `None` uses
    // `chunks`, which then hold the whole run.
    run_chunk_documents: Option<&HashMap<Uuid, Uuid>>,
    // The `updated_at` the batch stamps on its edges, so a semantic edge's
    // rows carry the properties its graph copy does.
    edge_updated_at: &str,
) -> (
    Vec<cognee_database::GraphNode>,
    Vec<cognee_database::GraphEdge>,
) {
    let chunk_data_map = chunk_document_map(chunks);
    let stamp_documents = run_chunk_documents.unwrap_or(&chunk_data_map);
    let entity_data_map = entity_document_map(entities, stamp_documents);

    let mut prov_nodes = entity_provenance_rows(
        id,
        entities,
        &chunk_data_map,
        stamp_documents,
        producers,
        &crate::stored_node::relation_sources(edges),
    );
    let type_owners = entity_type_owners(
        entities,
        &prov_nodes,
        producers,
        &chunk_data_map,
        &HashSet::new(),
    );
    let endpoints = EndpointOwners::new(&prov_nodes, &type_owners);
    prov_nodes.extend(timestamp_provenance_rows(
        id,
        timestamps,
        &chunk_data_map,
        producers,
    ));
    let mut prov_edges = semantic_edge_provenance_rows(
        id,
        edges,
        &chunk_data_map,
        &entity_data_map,
        producers,
        &endpoints,
        edge_updated_at,
    );
    prov_edges.extend(semantic_edge_provenance_rows(
        id,
        claimed_existing_edges,
        &chunk_data_map,
        &entity_data_map,
        producers,
        &endpoints,
        edge_updated_at,
    ));
    (prov_nodes, prov_edges)
}

/// Write provenance node and edge records to the relational database: the
/// rows [`provenance_rows`] builds, in one transaction.
///
/// Only the unit tests write a hand-built set this way; the persistence layer
/// builds the same rows and writes them itself.
#[allow(clippy::too_many_arguments)]
#[cfg(test)]
async fn upsert_provenance(
    db: &dyn RelationalDb,
    id: LedgerIdentity,
    chunks: &[DocumentChunk],
    entities: &[GraphNodePair],
    edges: &[GraphEdgePair],
    summaries: &[TextSummary],
    documents: &[Document],
    structural_edges: &[EdgeData],
    producers: &ArtifactProducers,
) -> Result<(), CognifyError> {
    let (prov_nodes, prov_edges) = provenance_rows(
        id,
        chunks,
        entities,
        edges,
        summaries,
        documents,
        structural_edges,
        producers,
        None,
        &HashSet::new(),
        &cognee_graph::edge_updated_at_now(),
    );
    // Write the node and edge provenance batches atomically: a failure partway
    // through rolls the whole group back (see `upsert_provenance_graph`).
    if !prov_nodes.is_empty() || !prov_edges.is_empty() {
        cognee_database::ProvenanceDb::upsert_provenance_graph(db, &prov_nodes, &prov_edges)
            .await?;
    }
    Ok(())
}

/// The ownership rows of `chunks`' DocumentChunk nodes, one per chunk, owned by
/// the chunk's document.
pub(crate) fn chunk_provenance_rows<'a>(
    id: LedgerIdentity,
    chunks: impl IntoIterator<Item = &'a DocumentChunk>,
) -> Vec<cognee_database::GraphNode> {
    let LedgerIdentity {
        tenant_id,
        user_id,
        dataset_id,
        pipeline_run_id,
    } = id;
    chunks
        .into_iter()
        .map(|chunk| {
            let data_id = chunk.document_id;
            let indexed_fields = chunk
                .base
                .get_metadata("index_fields")
                .cloned()
                .unwrap_or(json!(["text"]));
            cognee_database::GraphNode {
                id: provenance_node_id(tenant_id, user_id, dataset_id, data_id, chunk.base.id),
                slug: chunk.base.id,
                user_id,
                data_id,
                dataset_id,
                pipeline_run_id,
                label: Some(format!("chunk_{}", chunk.chunk_index)),
                node_type: chunk.base.data_type.clone(),
                indexed_fields,
                attributes: chunk.stored_node().ok(),
                created_at: Utc::now(),
            }
        })
        .collect()
}

/// The ownership rows of the EntityType nodes of `entities`: one row per
/// owning document in `type_owners` ([`entity_type_owners`]), built from the
/// run's first copy of each type, as the graph write takes it.
///
/// A type in `relation_sources` owns a new ontology edge in the write and
/// is stored without `relations` ([`StoredNode::stored_node_owning`]).
pub(crate) fn entity_type_provenance_rows(
    id: LedgerIdentity,
    entities: &[GraphNodePair],
    type_owners: &[(Uuid, Vec<Uuid>)],
    relation_sources: &HashSet<Uuid>,
) -> Vec<cognee_database::GraphNode> {
    let LedgerIdentity {
        tenant_id,
        user_id,
        dataset_id,
        pipeline_run_id,
    } = id;
    let mut types: HashMap<Uuid, &cognee_models::EntityType> = HashMap::new();
    for et in entities.iter().flat_map(|pair| pair.entity_types()) {
        types.entry(et.base.id).or_insert(et);
    }
    let mut prov_nodes = Vec::new();
    for (type_id, data_ids) in type_owners {
        let Some(et) = types.get(type_id) else {
            continue;
        };
        let indexed_fields = et
            .base
            .get_metadata("index_fields")
            .cloned()
            .unwrap_or(json!(["name"]));
        let attributes = et
            .stored_node_owning(relation_sources.contains(&et.base.id))
            .ok();
        for data_id in data_ids {
            prov_nodes.push(cognee_database::GraphNode {
                id: provenance_node_id(tenant_id, user_id, dataset_id, *data_id, et.base.id),
                slug: et.base.id,
                user_id,
                data_id: *data_id,
                dataset_id,
                pipeline_run_id,
                label: Some(et.name.clone()),
                node_type: et.base.data_type.clone(),
                indexed_fields: indexed_fields.clone(),
                attributes: attributes.clone(),
                created_at: Utc::now(),
            });
        }
    }
    prov_nodes
}

/// The provenance node and edge records of the chunks, entities, semantic
/// edges, summaries, entity types, documents and structural edges.
///
/// Mirrors the Python `upsert_nodes()` / `upsert_edges()` calls in
/// `add_data_points` (guarded by `if user and dataset and data:`).
///
/// Provenance records link graph nodes/edges back to the user, tenant,
/// dataset, and data item they originated from.
///
/// `producers` names every chunk that produced each merged entity and edge.
/// It is what turns a merged entity — and a merged edge — into one ownership
/// row per producing data item, so the artifact is removed only when its last
/// owning file is deleted. An empty set is a valid input: callers that build a
/// `SummarizedData` themselves get the previous single-`chunk_id` (entities)
/// and both-endpoints-agree (edges) attribution.
#[allow(clippy::too_many_arguments)]
pub(crate) fn provenance_rows(
    id: LedgerIdentity,
    chunks: &[DocumentChunk],
    entities: &[GraphNodePair],
    edges: &[GraphEdgePair],
    summaries: &[TextSummary],
    documents: &[Document],
    structural_edges: &[EdgeData],
    producers: &ArtifactProducers,
    // See `extraction_ownership_rows`.
    run_chunk_documents: Option<&HashMap<Uuid, Uuid>>,
    // The EntityTypes whose graph node this group writes first (see
    // `entity_type_owners`); empty outside a per-document writer.
    first_written_types: &HashSet<Uuid>,
    // See `extraction_ownership_rows`.
    edge_updated_at: &str,
) -> (
    Vec<cognee_database::GraphNode>,
    Vec<cognee_database::GraphEdge>,
) {
    use cognee_database::{GraphEdge, GraphNode};

    let LedgerIdentity {
        tenant_id,
        user_id,
        dataset_id,
        pipeline_run_id,
    } = id;

    // Build chunk_id → document_id map for tracing entity provenance back
    // to the originating Data item.
    let chunk_data_map = chunk_document_map(chunks);
    let stamp_documents = run_chunk_documents.unwrap_or(&chunk_data_map);
    let entity_data_map = entity_document_map(entities, stamp_documents);

    // ── Provenance nodes ────────────────────────────────────────────────
    // Entities. `extraction_ownership_rows` builds the same rows, with the same
    // ids; both are written, so these rows are upserted twice per group
    // (idempotent), as before O4a.
    let relation_sources = crate::stored_node::relation_sources(edges);
    let mut prov_nodes: Vec<GraphNode> = entity_provenance_rows(
        id,
        entities,
        &chunk_data_map,
        stamp_documents,
        producers,
        &relation_sources,
    );
    let type_owners = entity_type_owners(
        entities,
        &prov_nodes,
        producers,
        &chunk_data_map,
        first_written_types,
    );
    let endpoints = EndpointOwners::new(&prov_nodes, &type_owners);
    // The owners of an entity no producer set names, for its `is_a` edges,
    // and of every entity of the group, for an `is_a` edge to a type the
    // group writes first.
    let unproduced = unproduced_entity_owners(&prov_nodes, producers);
    let group_owners = group_entity_owners(&prov_nodes);

    prov_nodes.extend(chunk_provenance_rows(id, chunks));

    // TextSummaries
    for summary in summaries {
        let data_id = summary
            .made_from
            .and_then(|chunk_id| chunk_data_map.get(&chunk_id).copied())
            .unwrap_or(Uuid::nil());

        let indexed_fields = summary
            .base
            .get_metadata("index_fields")
            .cloned()
            .unwrap_or(json!(["text"]));

        prov_nodes.push(GraphNode {
            id: provenance_node_id(tenant_id, user_id, dataset_id, data_id, summary.base.id),
            slug: summary.base.id,
            user_id,
            data_id,
            dataset_id,
            pipeline_run_id,
            label: Some(format!("summary_{}", summary.base.id)),
            node_type: summary.base.data_type.clone(),
            indexed_fields,
            attributes: summary.stored_node().ok(),
            created_at: Utc::now(),
        });
    }

    // EntityTypes: one row per document that declared some entity with the
    // type (`entity_type_owners`). Since SDK-1694 O6 there is no nil-`data_id`
    // row beside them: that row claimed every type for every document, so no
    // data-scoped delete removed an EntityType; now the last declaring
    // document's delete does, as in Python (`get_data_related_nodes`). A nil
    // row is still a claim, so the types of a database written before then
    // stay until their dataset is deleted.
    prov_nodes.extend(entity_type_provenance_rows(
        id,
        entities,
        &type_owners,
        &relation_sources,
    ));

    // Documents. Python reaches the Document node by recursively walking each
    // DocumentChunk's `is_part_of` (a full Document DataPoint), so the Document
    // lands in `nodes` and `upsert_nodes(nodes, …)` writes its provenance row
    // keyed with the ctx `data_item.id`. Rust stores Documents explicitly (see
    // `add_data_points`), so we must register their provenance here too —
    // otherwise the Document graph node (slug == its id == the source Data
    // item's id) is never matched by the delete cleanup and leaks on hard
    // delete. The Document's id IS the Data item's id, so `data_id` = its id.
    for document in documents {
        let data_id = document.base.id;

        let indexed_fields = document
            .base
            .get_metadata("index_fields")
            .cloned()
            .unwrap_or(json!(["name"]));

        let label = if document.name.is_empty() {
            document.base.id.to_string()
        } else {
            document.name.clone()
        };

        prov_nodes.push(GraphNode {
            id: provenance_node_id(tenant_id, user_id, dataset_id, data_id, document.base.id),
            slug: document.base.id,
            user_id,
            data_id,
            dataset_id,
            pipeline_run_id,
            label: Some(label),
            node_type: document.base.data_type.clone(),
            indexed_fields,
            attributes: document.stored_node().ok(),
            created_at: Utc::now(),
        });
    }

    // Node provenance is written together with the edges below, in a single
    // transaction, so a mid-way failure cannot leave nodes without their edges.

    // ── Provenance edges ────────────────────────────────────────────────
    // Semantic edges from graph extraction — again the same rows
    // `extraction_ownership_rows` builds.
    let mut prov_edges: Vec<GraphEdge> = semantic_edge_provenance_rows(
        id,
        edges,
        &chunk_data_map,
        &entity_data_map,
        producers,
        &endpoints,
        edge_updated_at,
    );

    // The documents that produced a structural edge (SDK-1694 O5a), as
    // Python's per-document walk reaches it:
    // - `is_part_of` / `contains` (chunk → document / entity): the chunk's
    //   document;
    // - `made_from` (summary → chunk): the summarized chunk's document;
    // - `is_a` (entity → type): every document that declared the entity with
    //   that type, which an entity carrying several documents' types needs;
    // - anything else: none (a nil row, below).
    let summary_documents: HashMap<Uuid, Uuid> = summaries
        .iter()
        .filter_map(|summary| {
            let chunk_id = summary.made_from?;
            Some((summary.base.id, *chunk_data_map.get(&chunk_id)?))
        })
        .collect();
    let structural_edge_data_ids = |source: Uuid, target: Uuid, relationship: &str| -> Vec<Uuid> {
        match relationship {
            // The typed entity's fallback owners when no producer set names
            // it (`entity_type_owners`); none when another group's document
            // declared the pair.
            "is_a" => Some(producing_data_ids(
                producers.entity_type_chunks(source, target),
                &chunk_data_map,
            ))
            .filter(|data_ids| !data_ids.is_empty())
            .or_else(|| unproduced.get(&source).cloned())
            .or_else(|| {
                (first_written_types.contains(&target)
                    && producers.entity_type_chunks(source, target).is_empty())
                .then(|| group_owners.get(&source).cloned())
                .flatten()
            })
            .unwrap_or_default(),
            "is_part_of" | "contains" => chunk_data_map.get(&source).copied().into_iter().collect(),
            "made_from" => summary_documents
                .get(&source)
                .copied()
                .into_iter()
                .collect(),
            _ => Vec::new(),
        }
    };

    // Structural edges from get_graph_from_model (contains, is_a, made_from, etc.)
    // Python writes these to SQLite via upsert_edges() — Rust must match.
    for (source_id_str, target_id_str, rel_name, properties) in structural_edges {
        let source_id = Uuid::parse_str(source_id_str).unwrap_or(Uuid::nil());
        let target_id = Uuid::parse_str(target_id_str).unwrap_or(Uuid::nil());

        let attrs = edge_attributes(properties);

        // Sanitize before deriving the id and the slug, exactly as the semantic
        // branch above does. Python routes structural edges through the same
        // `upsert_edges`, which feeds `sanitized_edge_text` into both its uuid5
        // and `generate_edge_id`
        // (`cognee/modules/graph/methods/upsert_edges.py:41-57`). Deriving from
        // the raw name here while `conversions.rs` sanitizes `relationship_name`
        // on the way out left the two loops on opposite conventions and would
        // hand a NUL-bearing structural edge a different deterministic id than
        // Python produces for the same input.
        let rel_name = sanitize_str(rel_name);
        // Python's `upsert_edges` keys a `contains` edge on its `edge_text`
        // (`upsert_edges.py:39-44`), as the semantic branch above does. Every
        // structural `contains` edge has one since
        // `stamp_structural_edge_text`, and two files' chunks can share it
        // ("Document chunk mentions alice: …"). The run sweep only spares an
        // `EdgeType` row whose text another run's row claims *in this
        // column*, so it must hold the text, not the bare name.
        let edge_text = properties
            .get("edge_text")
            .and_then(serde_json::Value::as_str)
            .filter(|_| rel_name == "contains")
            .map(|text| Cow::Owned(sanitize_string(text.to_string())));
        let (row_text, label) = match edge_text {
            Some(text) => (text, Some(rel_name.into_owned())),
            None => (rel_name, None),
        };

        // One row per document that produced the edge (SDK-1694 O5a), as
        // Python's `upsert_edges` stamps the ctx `data_id`; a data-scoped
        // delete selects them by triple (`get_unique_edges_for_data`).
        //
        // Until O6 a nil-`data_id` row stood beside them, the row the delete
        // read through the edge's endpoints (`get_structural_edges_for_data`,
        // which still reads those of an older database). Only an edge no
        // document is known to have produced still gets one.
        let relationship = label.as_deref().unwrap_or(&row_text);
        let mut data_ids = structural_edge_data_ids(source_id, target_id, relationship);
        if data_ids.is_empty() && (relationship != "is_a" || !producers.is_recorded()) {
            // A structural edge no document is known to have produced: one of
            // none of the kinds above, or an `is_a` edge of a hand-built input
            // whose entity is not among its entities. An `is_a` edge without
            // a producer in a group graph building recorded was declared by
            // another group's document, whose rows hold it.
            data_ids.push(Uuid::nil());
        }
        let slug = edge_slug(&row_text);
        let row_text = row_text.into_owned();
        for data_id in data_ids {
            prov_edges.push(GraphEdge {
                // `data_id` is folded into the id like every other edge's, so
                // the nil and per-document rows coexist.
                id: provenance_edge_id(
                    tenant_id, user_id, dataset_id, data_id, source_id, &row_text, target_id,
                ),
                slug,
                user_id,
                data_id,
                dataset_id,
                pipeline_run_id,
                source_node_id: source_id,
                destination_node_id: target_id,
                relationship_name: row_text.clone(),
                label: label.clone(),
                attributes: attrs.clone(),
                created_at: Utc::now(),
            });
        }
    }
    (prov_nodes, prov_edges)
}

/// An edge's properties as a ledger row's `attributes` (Python's
/// `upsert_edges` stores `edge[3]`), or `None` when it has none.
fn edge_attributes(
    properties: &HashMap<Cow<'static, str>, serde_json::Value>,
) -> Option<serde_json::Value> {
    (!properties.is_empty()).then(|| {
        serde_json::Value::Object(
            properties
                .iter()
                .map(|(key, value)| (key.to_string(), value.clone()))
                .collect(),
        )
    })
}

/// Generate embeddings for chunks, entities, and summaries.
pub(crate) async fn generate_embeddings(
    chunks: &[DocumentChunk],
    entities: &[GraphNodePair],
    summaries: &[TextSummary],
    engine: Arc<dyn EmbeddingEngine>,
) -> Result<Vec<Embedding>, CognifyError> {
    let mut embeddings = Vec::new();

    if !chunks.is_empty() {
        let chunk_texts: Vec<_> = chunks.iter().map(|c| c.text.as_str()).collect();
        let chunk_vectors = cognee_embedding::embed_in_batches(engine.as_ref(), &chunk_texts)
            .await
            .map_err(|e| CognifyError::EmbeddingError(e.to_string()))?;

        for (chunk, vector) in chunks.iter().zip(chunk_vectors) {
            embeddings.push(Embedding::new(
                chunk.base.id,
                &chunk.base.data_type,
                "text",
                vector,
            ));
        }
    }

    if !entities.is_empty() {
        let entity_names: Vec<_> = entities.iter().map(|e| e.entity.name.as_str()).collect();
        let entity_vectors = cognee_embedding::embed_in_batches(engine.as_ref(), &entity_names)
            .await
            .map_err(|e| CognifyError::EmbeddingError(e.to_string()))?;

        for (entity, vector) in entities.iter().zip(entity_vectors) {
            embeddings.push(Embedding::new(
                entity.entity.base.id,
                "Entity",
                "name",
                vector,
            ));
        }
    }

    if !summaries.is_empty() {
        let summary_texts: Vec<_> = summaries.iter().map(|s| s.text.as_str()).collect();
        let summary_vectors = cognee_embedding::embed_in_batches(engine.as_ref(), &summary_texts)
            .await
            .map_err(|e| CognifyError::EmbeddingError(e.to_string()))?;

        for (summary, vector) in summaries.iter().zip(summary_vectors) {
            embeddings.push(Embedding::new(
                summary.base.id,
                "TextSummary",
                "text",
                vector,
            ));
        }
    }

    Ok(embeddings)
}

/// Return one vector per `texts[i]`, reusing `precomputed[ids[i]]` when present
/// and embedding only the texts whose id is missing. `ids` and `texts` must be
/// parallel slices.
async fn reuse_or_embed(
    engine: &Arc<dyn EmbeddingEngine>,
    precomputed: &std::collections::HashMap<Uuid, &[f32]>,
    ids: &[Uuid],
    texts: &[&str],
) -> Result<Vec<Vec<f32>>, CognifyError> {
    debug_assert_eq!(ids.len(), texts.len(), "ids and texts must be parallel");
    let missing_texts: Vec<&str> = ids
        .iter()
        .zip(texts)
        .filter(|(id, _)| !precomputed.contains_key(*id))
        .map(|(_, text)| *text)
        .collect();

    let fresh = if missing_texts.is_empty() {
        Vec::new()
    } else {
        cognee_embedding::embed_in_batches(engine.as_ref(), &missing_texts)
            .await
            .map_err(|e| CognifyError::EmbeddingError(e.to_string()))?
    };

    let mut fresh = fresh.into_iter();
    ids.iter()
        .map(|id| match precomputed.get(id) {
            // Copy once, here, at the point the owned vector is actually
            // needed — the map itself borrows from `precomputed_embeddings`
            // rather than holding a second copy of every vector (SDK-507).
            Some(vector) => Ok(vector.to_vec()),
            None => fresh
                .next()
                .ok_or_else(|| CognifyError::EmbeddingError("missing fresh embedding".into())),
        })
        .collect()
}

/// The `IndexSchema` reference scalars a custom (dynamic) model carries as its
/// own properties. Python copies them with `getattr(data_point, name, None)`
/// (`LanceDBAdapter.py:1696-1701`), so a custom model that declares e.g. a
/// `document_id` field gets it in the payload; any other model gets `null`.
fn dynamic_index_refs(properties: &serde_json::Map<String, serde_json::Value>) -> IndexRefs<'_> {
    let uuid = |key: &str| {
        properties
            .get(key)
            .and_then(serde_json::Value::as_str)
            .and_then(|s| Uuid::parse_str(s).ok())
    };
    let text = |key: &str| properties.get(key).and_then(serde_json::Value::as_str);
    IndexRefs {
        document_id: uuid("document_id"),
        document_name: text("document_name"),
        chunk_index: properties
            .get("chunk_index")
            .and_then(serde_json::Value::as_u64)
            .and_then(|i| usize::try_from(i).ok()),
        source_chunk_id: uuid("source_chunk_id"),
        external_metadata: text("external_metadata"),
    }
}

/// [`index_data_points_except`] with nothing left out.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
async fn index_data_points(
    chunks: &[DocumentChunk],
    entities: &[GraphNodePair],
    summaries: &[TextSummary],
    documents: &[Document],
    edge_types: &[EdgeType],
    dataset_id: Uuid,
    engine: Arc<dyn EmbeddingEngine>,
    vector_db: Arc<dyn VectorDB>,
    precomputed_embeddings: &[Embedding],
) -> Result<IndexedFieldsStats, CognifyError> {
    index_data_points_except(
        chunks,
        entities,
        summaries,
        documents,
        edge_types,
        dataset_id,
        engine,
        vector_db,
        precomputed_embeddings,
        &HashSet::new(),
        &[],
    )
    .await
}

/// Index data points in vector database, leaving out the entity types in
/// `embedded_types`: the ones an earlier persistence group of the same run
/// already embedded. Every other collection is indexed as handed in, so the
/// caller leaves those points out itself.
///
/// Every collection is written in windows of
/// [`cognee_vector::write_window_points`] inside a
/// bulk-load scope of its own, each preceded by
/// [`VectorDB::announce_bulk_write`] with the collection's total, so a backend
/// that tunes its index maintenance to the size of a write (pgvector) decides
/// as it did for the single call per collection this replaces. The scope
/// nests inside the one `cognify` holds — on a counting backend an inner
/// scope's end does no maintenance while an outer one is open — and stands in
/// for it when the task runs in a pipeline of the caller's own.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn index_data_points_except(
    chunks: &[DocumentChunk],
    entities: &[GraphNodePair],
    summaries: &[TextSummary],
    documents: &[Document],
    edge_types: &[EdgeType],
    dataset_id: Uuid,
    engine: Arc<dyn EmbeddingEngine>,
    vector_db: Arc<dyn VectorDB>,
    precomputed_embeddings: &[Embedding],
    embedded_types: &HashSet<Uuid>,
    // EntityTypes to index besides the types of `entities`: the new types of
    // entities whose own point an earlier group already wrote.
    extra_types: &[&cognee_models::EntityType],
) -> Result<IndexedFieldsStats, CognifyError> {
    // Each collection used to be embedded, built and written in one piece, so
    // all of its vectors and metadata were live at once — a copy that grew
    // with the corpus (SDK-507). A window bounds it.
    let window = cognee_vector::write_window_points(engine.dimension());
    // Same handling as `cognify`'s own scope: a store that rejects the hint
    // is written without it, and the scope is finished on success and failure
    // alike — a guard dropped on an error would leave the deferred work
    // queued instead of run.
    let bulk = match BulkLoadGuard::begin(vector_db.as_ref()).await {
        Ok(guard) => Some(guard),
        Err(e) => {
            warn!(error = %e, "index_data_points: vector store rejected the bulk-load scope");
            None
        }
    };
    let indexed = index_data_points_windowed_except(
        chunks,
        entities,
        summaries,
        documents,
        edge_types,
        dataset_id,
        engine,
        Arc::clone(&vector_db),
        precomputed_embeddings,
        window,
        embedded_types,
        extra_types,
    )
    .await;
    if let Some(bulk) = bulk
        && let Err(e) = bulk.finish().await
    {
        warn!(error = %e, "index_data_points: vector store failed to finish its bulk load");
    }
    indexed
}

/// Announce `points` points to `data_type`/`field_name`, the total the
/// windows that follow add up to (see [`index_data_points_except`]).
async fn announce_index_write(
    vector_db: &Arc<dyn VectorDB>,
    data_type: &str,
    field_name: &str,
    points: usize,
) -> Result<(), CognifyError> {
    vector_db
        .announce_bulk_write(data_type, field_name, points)
        .await
        .map_err(|e| CognifyError::VectorDBError(e.to_string()))
}

/// [`index_data_points`] with an explicit window size, so tests can drive a
/// multi-window write over a handful of points.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
async fn index_data_points_windowed(
    chunks: &[DocumentChunk],
    entities: &[GraphNodePair],
    summaries: &[TextSummary],
    documents: &[Document],
    edge_types: &[EdgeType],
    dataset_id: Uuid,
    engine: Arc<dyn EmbeddingEngine>,
    vector_db: Arc<dyn VectorDB>,
    precomputed_embeddings: &[Embedding],
    window: usize,
) -> Result<IndexedFieldsStats, CognifyError> {
    index_data_points_windowed_except(
        chunks,
        entities,
        summaries,
        documents,
        edge_types,
        dataset_id,
        engine,
        vector_db,
        precomputed_embeddings,
        window,
        &HashSet::new(),
        &[],
    )
    .await
}

/// [`index_data_points_except`] with an explicit window size.
#[allow(clippy::too_many_arguments)]
async fn index_data_points_windowed_except(
    chunks: &[DocumentChunk],
    entities: &[GraphNodePair],
    summaries: &[TextSummary],
    documents: &[Document],
    edge_types: &[EdgeType],
    dataset_id: Uuid,
    engine: Arc<dyn EmbeddingEngine>,
    vector_db: Arc<dyn VectorDB>,
    precomputed_embeddings: &[Embedding],
    window: usize,
    embedded_types: &HashSet<Uuid>,
    extra_types: &[&cognee_models::EntityType],
) -> Result<IndexedFieldsStats, CognifyError> {
    let mut stats = IndexedFieldsStats::default();
    let dimension = engine.dimension();
    let window = window.max(1);

    // Vectors already produced by `generate_embeddings`, keyed by data point id,
    // so the chunk/entity/summary collections below reuse them rather than
    // re-embedding the same text.
    // Borrowed, not cloned (SDK-507): this map used to hold a second full copy
    // of every chunk, entity and summary vector for the whole of
    // `index_data_points` — ~1 GB at 1536 dimensions on a 170k-chunk corpus,
    // live alongside the retained originals and the per-collection copies.
    let precomputed: std::collections::HashMap<Uuid, &[f32]> = precomputed_embeddings
        .iter()
        .map(|e| (e.data_point_id, e.vector.as_slice()))
        .collect();

    // Display names of the chunks' documents, as Python's chunkers stamp
    // `DocumentChunk.document_name` (`name or basename(raw_data_location)`):
    // the fallback for a chunk built without one (every producer sets it via
    // `DocumentChunk::inherit_document_refs`), whose document is in this batch.
    let document_names: HashMap<Uuid, &str> = documents
        .iter()
        .map(|doc| (doc.base.id, doc.display_name()))
        .collect();

    // 1. Index the chunks' `text` field: document chunks into
    //    `DocumentChunk_text`, DLT rows into their own `DltRow_text` (Python's
    //    `DltRow.vector_collection()`; chunk search is documents-only).
    let (dlt_rows, document_chunks): (Vec<&DocumentChunk>, Vec<&DocumentChunk>) =
        chunks.iter().partition(|chunk| chunk.is_dlt_row());
    for (data_type, chunks) in [
        ("DocumentChunk", &document_chunks),
        (DLT_ROW_TYPE, &dlt_rows),
    ] {
        if chunks.is_empty() {
            continue;
        }
        if !vector_db
            .has_collection(data_type, "text")
            .await
            .map_err(|e| CognifyError::VectorDBError(e.to_string()))?
        {
            vector_db
                .create_collection(data_type, "text", dimension)
                .await
                .map_err(|e| CognifyError::VectorDBError(e.to_string()))?;
        }

        announce_index_write(&vector_db, data_type, "text", chunks.len()).await?;
        for chunk_window in chunks.chunks(window) {
            let ids: Vec<Uuid> = chunk_window.iter().map(|c| c.base.id).collect();
            let texts: Vec<_> = chunk_window.iter().map(|c| c.text.as_str()).collect();
            let vectors = reuse_or_embed(&engine, &precomputed, &ids, &texts).await?;

            let points: Vec<VectorPoint> = chunk_window
                .iter()
                .zip(vectors)
                .map(|(chunk, vector)| {
                    // Python's `IndexSchema` row. The text is moved into the
                    // payload as the one copy we have to make (SDK-507).
                    // `document_name` and `external_metadata` are the
                    // chunk's own copies of its document's, as Python's
                    // `getattr` reads them, so a chunk indexed without its
                    // document in `documents` keeps its name.
                    let refs = IndexRefs {
                        document_id: Some(chunk.document_id),
                        document_name: chunk
                            .document_name
                            .as_deref()
                            .or_else(|| document_names.get(&chunk.document_id).copied()),
                        chunk_index: Some(chunk.chunk_index),
                        external_metadata: chunk.external_metadata.as_deref(),
                        ..IndexRefs::default()
                    };
                    VectorPoint {
                        id: chunk.base.id,
                        vector,
                        metadata: index_schema_payload(
                            &chunk.base,
                            chunk.text.clone(),
                            &refs,
                            Some(dataset_id),
                        ),
                    }
                })
                .collect();

            vector_db
                .index_points(data_type, "text", &points)
                .await
                .map_err(|e| CognifyError::VectorDBError(e.to_string()))?;
        }

        stats.record(data_type, "text", chunks.len());
        info!("Indexed {} {data_type} chunks", chunks.len());
    }

    // 2a. Index Entity.name field
    if !entities.is_empty() {
        if !vector_db
            .has_collection("Entity", "name")
            .await
            .map_err(|e| CognifyError::VectorDBError(e.to_string()))?
        {
            vector_db
                .create_collection("Entity", "name", dimension)
                .await
                .map_err(|e| CognifyError::VectorDBError(e.to_string()))?;
        }

        announce_index_write(&vector_db, "Entity", "name", entities.len()).await?;
        for entity_window in entities.chunks(window) {
            let ids: Vec<Uuid> = entity_window.iter().map(|e| e.entity.base.id).collect();
            let names: Vec<_> = entity_window
                .iter()
                .map(|e| e.entity.name.as_str())
                .collect();
            let vectors = reuse_or_embed(&engine, &precomputed, &ids, &names).await?;

            let points: Vec<VectorPoint> = entity_window
                .iter()
                .zip(vectors)
                .map(|(entity, vector)| {
                    // Python's `IndexSchema` row: `text` is the name. The
                    // entity's type and description are not in it (D1: Python
                    // shows a description only for fact-reviewed entities, read
                    // from the graph, never from the payload).
                    VectorPoint {
                        id: entity.entity.base.id,
                        vector,
                        metadata: index_schema_payload(
                            &entity.entity.base,
                            entity.entity.name.clone(),
                            &IndexRefs::default(),
                            Some(dataset_id),
                        ),
                    }
                })
                .collect();

            vector_db
                .index_points("Entity", "name", &points)
                .await
                .map_err(|e| CognifyError::VectorDBError(e.to_string()))?;
        }

        stats.record("Entity", "name", entities.len());
        info!("Indexed {} entity names", entities.len());
    }

    // 2b. Index EntityType.name field (deduplicated by EntityType ID)
    {
        let mut seen_ids = std::collections::HashSet::new();
        let unique_entity_types: Vec<&cognee_models::EntityType> = entities
            .iter()
            .flat_map(|pair| pair.entity_types())
            .chain(extra_types.iter().copied())
            .filter(|et| !embedded_types.contains(&et.base.id) && seen_ids.insert(et.base.id))
            .collect();

        if !unique_entity_types.is_empty() {
            if !vector_db
                .has_collection("EntityType", "name")
                .await
                .map_err(|e| CognifyError::VectorDBError(e.to_string()))?
            {
                vector_db
                    .create_collection("EntityType", "name", dimension)
                    .await
                    .map_err(|e| CognifyError::VectorDBError(e.to_string()))?;
            }

            announce_index_write(&vector_db, "EntityType", "name", unique_entity_types.len())
                .await?;
            for type_window in unique_entity_types.chunks(window) {
                let type_names: Vec<_> = type_window.iter().map(|et| et.name.as_str()).collect();
                let vectors = cognee_embedding::embed_in_batches(engine.as_ref(), &type_names)
                    .await
                    .map_err(|e| CognifyError::EmbeddingError(e.to_string()))?;

                let points: Vec<VectorPoint> = type_window
                    .iter()
                    .zip(vectors)
                    .map(|(et, vector)| VectorPoint {
                        id: et.base.id,
                        vector,
                        metadata: index_schema_payload(
                            &et.base,
                            et.name.clone(),
                            &IndexRefs::default(),
                            Some(dataset_id),
                        ),
                    })
                    .collect();

                vector_db
                    .index_points("EntityType", "name", &points)
                    .await
                    .map_err(|e| CognifyError::VectorDBError(e.to_string()))?;
            }

            stats.record("EntityType", "name", unique_entity_types.len());
            info!("Indexed {} entity type names", unique_entity_types.len());
        }
    }

    // 3. Index TextSummary.text field
    if !summaries.is_empty() {
        if !vector_db
            .has_collection("TextSummary", "text")
            .await
            .map_err(|e| CognifyError::VectorDBError(e.to_string()))?
        {
            vector_db
                .create_collection("TextSummary", "text", dimension)
                .await
                .map_err(|e| CognifyError::VectorDBError(e.to_string()))?;
        }

        announce_index_write(&vector_db, "TextSummary", "text", summaries.len()).await?;
        for summary_window in summaries.chunks(window) {
            let ids: Vec<Uuid> = summary_window.iter().map(|s| s.base.id).collect();
            let texts: Vec<_> = summary_window.iter().map(|s| s.text.as_str()).collect();
            let vectors = reuse_or_embed(&engine, &precomputed, &ids, &texts).await?;

            let points: Vec<VectorPoint> = summary_window
                .iter()
                .zip(vectors)
                .map(|(summary, vector)| {
                    // Python's `IndexSchema` row; `source_chunk_id` pairs the
                    // summary with its chunk in hybrid search.
                    let refs = IndexRefs {
                        source_chunk_id: summary.source_chunk_id,
                        ..IndexRefs::default()
                    };
                    VectorPoint {
                        id: summary.base.id,
                        vector,
                        metadata: index_schema_payload(
                            &summary.base,
                            summary.text.clone(),
                            &refs,
                            Some(dataset_id),
                        ),
                    }
                })
                .collect();

            vector_db
                .index_points("TextSummary", "text", &points)
                .await
                .map_err(|e| CognifyError::VectorDBError(e.to_string()))?;
        }

        stats.record("TextSummary", "text", summaries.len());
        info!("Indexed {} summaries", summaries.len());
    }

    // 5. Index EdgeType.relationship_name field
    if !edge_types.is_empty() {
        if !vector_db
            .has_collection("EdgeType", "relationship_name")
            .await
            .map_err(|e| CognifyError::VectorDBError(e.to_string()))?
        {
            vector_db
                .create_collection("EdgeType", "relationship_name", dimension)
                .await
                .map_err(|e| CognifyError::VectorDBError(e.to_string()))?;
        }

        announce_index_write(
            &vector_db,
            "EdgeType",
            "relationship_name",
            edge_types.len(),
        )
        .await?;
        for edge_type_window in edge_types.chunks(window) {
            let names: Vec<&str> = edge_type_window
                .iter()
                .map(|et| et.relationship_name.as_str())
                .collect();
            let vectors = cognee_embedding::embed_in_batches(engine.as_ref(), &names)
                .await
                .map_err(|e| CognifyError::EmbeddingError(e.to_string()))?;

            let points: Vec<VectorPoint> = edge_type_window
                .iter()
                .zip(vectors)
                .map(|(et, vector)| {
                    // Python's `IndexSchema` row: the retrieval text is `text`.
                    VectorPoint {
                        id: et.base.id,
                        vector,
                        metadata: index_schema_payload(
                            &et.base,
                            et.relationship_name.clone(),
                            &IndexRefs::default(),
                            Some(dataset_id),
                        ),
                    }
                })
                .collect();

            vector_db
                .index_points("EdgeType", "relationship_name", &points)
                .await
                .map_err(|e| CognifyError::VectorDBError(e.to_string()))?;
        }

        stats.record("EdgeType", "relationship_name", edge_types.len());
        info!("Indexed {} edge types", edge_types.len());
    }

    // 6. Index Documents by name into `{ConcreteType}_name` collections
    //    (e.g. TextDocument_name, PdfDocument_name). Python indexes every
    //    Document subclass via its `index_fields=["name"]`
    //    (index_data_points.py:39-52). We group by the concrete subclass
    //    `data_type` so the collection names match Python's class names.
    if !documents.is_empty() {
        // Preserve a stable iteration order so the embed batches are
        // deterministic; group documents by their concrete type name.
        let mut by_type: std::collections::BTreeMap<&str, Vec<&Document>> =
            std::collections::BTreeMap::new();
        for d in documents {
            by_type
                .entry(d.base.data_type.as_str())
                .or_default()
                .push(d);
        }

        for (type_name, docs) in by_type {
            if !vector_db
                .has_collection(type_name, "name")
                .await
                .map_err(|e| CognifyError::VectorDBError(e.to_string()))?
            {
                vector_db
                    .create_collection(type_name, "name", dimension)
                    .await
                    .map_err(|e| CognifyError::VectorDBError(e.to_string()))?;
            }

            announce_index_write(&vector_db, type_name, "name", docs.len()).await?;
            for doc_window in docs.chunks(window) {
                let names: Vec<&str> = doc_window.iter().map(|d| d.name.as_str()).collect();
                let vectors = cognee_embedding::embed_in_batches(engine.as_ref(), &names)
                    .await
                    .map_err(|e| CognifyError::EmbeddingError(e.to_string()))?;

                let points: Vec<VectorPoint> = doc_window
                    .iter()
                    .zip(vectors)
                    .map(|(doc, vector)| {
                        // Python's `IndexSchema` row: `text` is the name, and
                        // `external_metadata` is the document's own JSON text.
                        let refs = IndexRefs {
                            external_metadata: doc.external_metadata.as_deref(),
                            ..IndexRefs::default()
                        };
                        VectorPoint {
                            id: doc.base.id,
                            vector,
                            metadata: index_schema_payload(
                                &doc.base,
                                doc.name.clone(),
                                &refs,
                                Some(dataset_id),
                            ),
                        }
                    })
                    .collect();

                vector_db
                    .index_points(type_name, "name", &points)
                    .await
                    .map_err(|e| CognifyError::VectorDBError(e.to_string()))?;
            }

            stats.record(type_name, "name", docs.len());
            info!("Indexed {} {}", docs.len(), type_name);
        }
    }

    Ok(stats)
}

// ---------------------------------------------------------------------------
// TypedTask factories
// ---------------------------------------------------------------------------

/// Name used by the executor's `stamp_tree_dyn` for the `classify_documents` task.
///
/// Kept as a `const` so the inline `stamp_provenance` literals removed in LIB-06-03
/// stay byte-stable with the executor's automatic stamp. Matches the historical
/// inline literal `"classify_documents"` at the convenience function call site.
pub const CLASSIFY_DOCUMENTS_TASK_NAME: &str = "classify_documents";
pub const EXTRACT_CHUNKS_TASK_NAME: &str = "extract_chunks_from_documents";
pub const EXTRACT_GRAPH_TASK_NAME: &str = "extract_graph_from_data";
/// Name of the fused **pipeline stage** that runs graph extraction and
/// summarization concurrently — [`make_extract_graph_and_summarize_task`].
///
/// Matches the name of the single Python task it ports
/// (`cognify.py:350-375`), which is also why both halves' `*_TASK_RANK`
/// constants are 3. It is also what `DataPoint.source_task` carries on every
/// `TextSummary`: Python's `run_tasks_base._stamp_provenance` stamps the
/// yielded summaries with the merged task's name, while Entity and EntityType
/// keep [`EXTRACT_GRAPH_TASK_NAME`] (stamped inside `extract_graph_from_data`).
pub const EXTRACT_GRAPH_AND_SUMMARIZE_TASK_NAME: &str = "extract_graph_and_summarize";
pub const ADD_DATA_POINTS_TASK_NAME: &str = "add_data_points";
/// Name of the pipeline stage that extracts, summarizes and saves each
/// document as soon as it is complete — [`make_cognify_documents_task`]
/// (SDK-1694 O4b). It is Python's `extract_graph_and_summarize` and
/// `add_data_points` run per data item; nothing is stamped with this name:
/// what it produces keeps the stamps of those two tasks.
pub const COGNIFY_DOCUMENTS_TASK_NAME: &str = "extract_graph_summarize_and_add_data_points";

/// `topological_rank` stamped on every DataPoint emitted by
/// `classify_documents`.
///
/// # What these constants are
///
/// `DataPoint.topological_rank` is the 1-based index of the pipeline stage
/// that created the node; the visualization's Story / Flow layouts use it as
/// the column number. Python derives it at runtime from a **deduplicated**
/// task-name sequence — `task_sequence.index(task_name) + 1`
/// (`run_tasks_base.py:181-190`) — and writes it in `_stamp_provenance`
/// (`:69-75`) only while the field is still unset (`None` or the `0`
/// sentinel). The `*_TASK_RANK` constants below are Rust's equivalent, and
/// they are keyed to **Python's** stage boundaries, not Rust's.
///
/// # Why they are not simply 1..=5
///
/// Python's default task list is
/// `[classify_documents, extract_chunks_from_documents,
/// extract_graph_and_summarize, add_data_points, extract_dlt_fk_edges]`
/// (`cognify.py:350-375`), so its deduplicated sequence numbers
/// `extract_graph_and_summarize` **3** and `add_data_points` **4**. Rust runs
/// one fused stage there too — [`make_extract_graph_and_summarize_task`] — but
/// its two halves stamp their own `source_task`, so both share rank **3** and
/// `add_data_points` keeps Python's **4**. (These constants predate the fusion:
/// while the halves were still two sequential pipeline stages, numbering them
/// 3 and 4 would have pushed `add_data_points` to 5 and given the same node
/// type a different column in each SDK. Sharing 3 was already the answer, which
/// is why fusing them changed no rank.)
///
/// That is the list with early chunk indexing **off**. On (the default),
/// Python adds `find_indexed_chunks` as slot 3, so the fused task is 4 and
/// `add_data_points` 5; the default pipeline's document stage stamps those
/// then ([`cognify_documents_task_ranks`],
/// [`EARLY_INDEXING_EXTRACT_GRAPH_TASK_RANK`]). The constants here stay the
/// off values the standalone factories use.
///
/// # How the value actually reaches the DataPoint
///
/// Both the convenience [`cognify`] entry point and an explicit
/// `cognee_core::execute(&build_cognify_pipeline(..), ..)` run the same
/// pipeline through the executor, and the executor stamps `first_index + 1`
/// on every output it recognises. These constants still win, for two
/// independent reasons:
///
/// 1. the in-body [`stamp_provenance`] calls run *inside* the task closure,
///    so they land before the executor's post-task walk and the
///    `None | Some(0)` write-once guard makes the later stamp a no-op; and
/// 2. cognify's task outputs are wrapper structs (`ClassifiedDocuments`,
///    `ExtractedGraphData`, …) that are not `HasDataPoint`, so
///    `cognee_core::provenance::stamp_tree_dyn` does not recognise them and
///    the executor never reaches the nested DataPoints at all.
///
/// The consequence is that reordering [`build_cognify_pipeline`] without
/// updating these constants silently corrupts the ranks — nothing errors and
/// no test fails. Custom pipelines composed from the public
/// `make_*_task` factories must use the `make_*_task_with_rank` variants to
/// supply their own positions (see [`make_extract_graph_task_with_rank`]).
///
/// Python parity: `run_tasks_base.py:69-75` / `:181-190`,
/// `cognify.py:350-375`.
pub const CLASSIFY_DOCUMENTS_TASK_RANK: i32 = 1;
/// `topological_rank` for `extract_chunks_from_documents`; see
/// [`CLASSIFY_DOCUMENTS_TASK_RANK`].
pub const EXTRACT_CHUNKS_TASK_RANK: i32 = 2;
/// `topological_rank` for `extract_graph_from_data` — the first half of
/// Python's fused `extract_graph_and_summarize` stage; see
/// [`CLASSIFY_DOCUMENTS_TASK_RANK`].
pub const EXTRACT_GRAPH_TASK_RANK: i32 = 3;
/// `topological_rank` for `summarize_text`. **Deliberately equal to
/// [`EXTRACT_GRAPH_TASK_RANK`]**: Python fuses both into the single
/// `extract_graph_and_summarize` task, which occupies one slot in its
/// deduplicated task sequence. See [`CLASSIFY_DOCUMENTS_TASK_RANK`].
pub const SUMMARIZE_TEXT_TASK_RANK: i32 = 3;
/// `topological_rank` for `add_data_points`; 4 in Python because the fused
/// graph+summarize stage takes only slot 3. See
/// [`CLASSIFY_DOCUMENTS_TASK_RANK`].
pub const ADD_DATA_POINTS_TASK_RANK: i32 = 4;
/// `topological_rank` for Python's `find_indexed_chunks`, the task early
/// chunk indexing adds after chunking (`cognify.py:1018-1029`). It stamps
/// nothing new (the chunks it yields are ranked already); it only moves the
/// tasks after it one slot on. See [`cognify_documents_task_ranks`].
pub const FIND_INDEXED_CHUNKS_TASK_RANK: i32 = 3;
/// [`EXTRACT_GRAPH_TASK_RANK`] / [`SUMMARIZE_TEXT_TASK_RANK`] when early
/// chunk indexing is on: Python's `extract_graph_and_summarize` follows
/// `find_indexed_chunks`. See [`cognify_documents_task_ranks`].
pub const EARLY_INDEXING_EXTRACT_GRAPH_TASK_RANK: i32 = 4;
/// [`ADD_DATA_POINTS_TASK_RANK`] when early chunk indexing is on. See
/// [`cognify_documents_task_ranks`].
pub const EARLY_INDEXING_ADD_DATA_POINTS_TASK_RANK: i32 = 5;

/// Pipeline name carried by cognify task stamps (locked Decision 14 of
/// LIB-06), matching Python's `pipeline_name="cognify_pipeline"` argument to
/// `run_tasks` (`cognify.py:298`). Written to `DataPoint.source_pipeline` by
/// the per-task in-body stamping below, used as the `pipeline_runs` row name
/// by [`build_cognify_pipeline`], and the value the visualization's
/// operations catalog matches on to mark a stage as observed.
pub const COGNIFY_PIPELINE_STAMP_NAME: &str = "cognify_pipeline";

/// Resolve the user label for in-body stamping from a [`TaskContext`].
///
/// Mirrors [`cognee_core::PipelineContext::user_label`]: prefer
/// `user_email`, fall back to `user_id.to_string()`, else `None`.
pub(crate) fn user_label_from_ctx(ctx: &Arc<cognee_core::TaskContext>) -> Option<String> {
    ctx.pipeline_ctx.as_ref().and_then(|p| p.user_label())
}

/// The run every ownership row written by this task is attributed to.
///
/// The executor sets it on the context before any task runs, and it is the same
/// value it writes to `pipeline_runs.pipeline_run_id`. `None` only when the
/// task is driven outside a pipeline executor.
pub(crate) fn pipeline_run_id_from_ctx(ctx: &Arc<cognee_core::TaskContext>) -> Option<Uuid> {
    ctx.pipeline_ctx.as_ref().and_then(|p| p.run_id)
}

// ── Rank-overriding factory variants ───────────────────────────────────────
//
// Every `make_*_task` factory below is public API, so an embedder can compose
// a custom pipeline that puts a stage at a different position than
// [`build_cognify_pipeline`] does. Because the rank is stamped in-body (see
// [`CLASSIFY_DOCUMENTS_TASK_RANK`] for why the executor's positional stamp
// never wins), a mis-positioned stage would otherwise emit the default
// pipeline's rank on every node — silently mis-rendering the visualization's
// Flow layout with no error and no failing test.
//
// Each factory therefore comes in two flavours:
//
// * `make_x_task(..)` — rank fixed to the Python-parity constant. Use this
//   inside (or alongside) the default pipeline.
// * `make_x_task_with_rank(.., rank)` — `rank` is the 1-based position the
//   stage occupies in the caller's pipeline. Pass `0` to suppress the in-body
//   rank write entirely and leave `topological_rank` at its `0` sentinel.

/// Build a [`TypedTask`] that classifies Data items into Documents.
///
/// The returned task does **not** carry a name; the pipeline builder
/// [`build_cognify_pipeline`] wraps it with [`CLASSIFY_DOCUMENTS_TASK_NAME`].
///
/// In-body provenance stamping: stamps every emitted `Document` with
/// `source_pipeline = `[`COGNIFY_PIPELINE_STAMP_NAME`] and `source_task =
/// "classify_documents"`. Necessary because `ClassifiedDocuments` is a
/// non-`HasDataPoint` wrapper not walked by the executor's `stamp_tree_dyn`
/// (LIB-06-03 fixup).
pub fn make_classify_documents_task(
    failure_policy: FailurePolicy,
) -> TypedTask<CognifyInput, ClassifiedDocuments> {
    make_classify_documents_task_with_rank(CLASSIFY_DOCUMENTS_TASK_RANK, failure_policy)
}

/// [`make_classify_documents_task`] with a caller-chosen `topological_rank`.
pub fn make_classify_documents_task_with_rank(
    rank: i32,
    failure_policy: FailurePolicy,
) -> TypedTask<CognifyInput, ClassifiedDocuments> {
    TypedTask::sync(move |input: &CognifyInput, ctx| {
        // `?` boxes the `CognifyError` rather than stringifying it, so
        // `cognify()` can downcast the executor's `TaskFailed` back to the
        // typed error — which is what turns a failure that is "merely thrown"
        // into one that is reported.
        let mut classified = classify_documents(input, failure_policy)?;
        stamp_classified_documents(&mut classified, &ctx, rank);
        Ok(Box::new(classified))
    })
}

/// [`make_classify_documents_task_with_rank`] behind [`make_code_routes_task`]:
/// classifies the standard items the code routes left and seeds the stage's
/// report with the routes' own, so a repo item's failure, the items a
/// `FailFast` stop left unreached and the repo items that loaded all reach
/// the run's report and its item total.
pub fn make_classify_routed_documents_task(
    rank: i32,
    failure_policy: FailurePolicy,
) -> TypedTask<RoutedCognifyInput, ClassifiedDocuments> {
    TypedTask::sync(move |routed: &RoutedCognifyInput, ctx| {
        let mut classified = classify_documents(&routed.input, failure_policy)?;
        // Both reports were built fresh (`with_policy`), so `absorb`'s
        // independence rule holds.
        let mut failures = routed.failures.clone();
        failures.absorb(&classified.failures);
        classified.failures = failures;
        stamp_classified_documents(&mut classified, &ctx, rank);
        Ok(Box::new(classified))
    })
}

/// Stamp every classified `Document` with the classify task's provenance.
fn stamp_classified_documents(
    classified: &mut ClassifiedDocuments,
    ctx: &Arc<cognee_core::TaskContext>,
    rank: i32,
) {
    let user_label = user_label_from_ctx(ctx);
    for doc in &mut classified.documents {
        stamp_provenance(
            &mut doc.base,
            COGNIFY_PIPELINE_STAMP_NAME,
            CLASSIFY_DOCUMENTS_TASK_NAME,
            user_label.as_deref(),
            rank,
        );
    }
}

/// Build a [`TypedTask`] that extracts text chunks from classified documents.
///
/// In-body provenance stamping: stamps every emitted `DocumentChunk`
/// with `source_task = "extract_chunks_from_documents"`. Documents
/// inherited from the upstream wrapper keep their already-set stamp via
/// the `is_none()` guard inside [`stamp_provenance`].
///
/// `chunker` is the chunker every document goes through, or `None` for the
/// default per-format dispatch; see [`CognifyConfig::chunker`].
#[allow(clippy::too_many_arguments)]
pub fn make_extract_chunks_task(
    storage: Arc<dyn StorageTrait>,
    max_chunk_size: usize,
    token_counter_kind: TokenCounterKind,
    token_count_mode: TokenCountMode,
    db: Option<Arc<dyn RelationalDb>>,
    loader_registry: Arc<LoaderRegistry>,
    failure_policy: FailurePolicy,
    chunker: Option<Arc<dyn Chunker>>,
) -> TypedTask<ClassifiedDocuments, ExtractedChunks> {
    make_extract_chunks_task_with_rank(
        storage,
        max_chunk_size,
        token_counter_kind,
        token_count_mode,
        db,
        loader_registry,
        failure_policy,
        chunker,
        EXTRACT_CHUNKS_TASK_RANK,
    )
}

/// [`make_extract_chunks_task`] with a caller-chosen `topological_rank`.
#[allow(clippy::too_many_arguments)]
pub fn make_extract_chunks_task_with_rank(
    storage: Arc<dyn StorageTrait>,
    max_chunk_size: usize,
    token_counter_kind: TokenCounterKind,
    token_count_mode: TokenCountMode,
    db: Option<Arc<dyn RelationalDb>>,
    loader_registry: Arc<LoaderRegistry>,
    failure_policy: FailurePolicy,
    chunker: Option<Arc<dyn Chunker>>,
    rank: i32,
) -> TypedTask<ClassifiedDocuments, ExtractedChunks> {
    TypedTask::async_fn(move |input: &ClassifiedDocuments, ctx| {
        let input = input.clone();
        let storage = Arc::clone(&storage);
        let db = db.clone();
        let chunker = chunker.clone();
        let token_counter_kind = token_counter_kind.clone();
        let loader_registry = Arc::clone(&loader_registry);
        let user_label = user_label_from_ctx(&ctx);
        Box::pin(async move {
            let mut extracted = extract_chunks_from_documents(
                &input,
                &*storage,
                max_chunk_size,
                token_counter_kind,
                token_count_mode,
                db.as_deref(),
                &loader_registry,
                failure_policy,
                chunker.as_deref(),
            )
            .await?;
            for chunk in &mut extracted.chunks {
                stamp_provenance(
                    &mut chunk.base,
                    COGNIFY_PIPELINE_STAMP_NAME,
                    EXTRACT_CHUNKS_TASK_NAME,
                    user_label.as_deref(),
                    rank,
                );
            }
            // Documents carried forward keep their earlier stamp from
            // `classify_documents`; only stamp any that are still unstamped
            // (idempotent via the `is_none` guards).
            for doc in &mut extracted.documents {
                stamp_provenance(
                    &mut doc.base,
                    COGNIFY_PIPELINE_STAMP_NAME,
                    EXTRACT_CHUNKS_TASK_NAME,
                    user_label.as_deref(),
                    rank,
                );
            }
            Ok(Box::new(extracted))
        })
    })
}

/// Build a [`TypedTask`] that extracts knowledge graphs from chunks via LLM.
///
/// In-body provenance stamping: stamps `entities[*].entity`,
/// `entities[*].entity_type` with `source_task = "extract_graph_from_data"`.
/// Carried-forward chunks/documents keep their earlier stamp via the
/// idempotent `is_none()` guards inside [`stamp_provenance`].
pub fn make_extract_graph_task(
    llm: Arc<dyn Llm>,
    graph_db: Arc<dyn GraphDBTrait>,
    ontology_resolver: Arc<dyn OntologyResolver>,
    db: Arc<dyn RelationalDb>,
    config: CognifyConfig,
) -> TypedTask<ExtractedChunks, ExtractedGraphData> {
    make_extract_graph_task_with_rank(
        llm,
        graph_db,
        ontology_resolver,
        db,
        config,
        EXTRACT_GRAPH_TASK_RANK,
    )
}

/// [`make_extract_graph_task`] with a caller-chosen `topological_rank`.
///
/// `rank` is stamped on what the stage emits besides the extracted graph: the
/// summaries a graph backend produces and the nodes of a custom graph schema.
/// The Entities, EntityTypes and Timestamps graph building constructs carry no
/// rank, as in Python, whose extraction stamp writes none
/// (`extract_graph_from_data.py:90-113`; see [`stamp_entity_provenance`]).
///
/// The stage writes nothing: it builds the graph and, when
/// [`CognifyConfig::create_web_page_nodes`] is on, the WebPage / WebSite
/// artifacts, and hands them to the persistence step ([`add_data_points`]).
/// Its only read of a store is the existing-edge check on `graph_db`. The
/// relational database argument is unused since that move; it stays so the
/// signature does not change before the stages are reworked.
pub fn make_extract_graph_task_with_rank(
    llm: Arc<dyn Llm>,
    graph_db: Arc<dyn GraphDBTrait>,
    ontology_resolver: Arc<dyn OntologyResolver>,
    _db: Arc<dyn RelationalDb>,
    config: CognifyConfig,
    rank: i32,
) -> TypedTask<ExtractedChunks, ExtractedGraphData> {
    TypedTask::async_fn(move |input: &ExtractedChunks, ctx| {
        let input = input.clone();
        let llm = Arc::clone(&llm);
        let graph_db = Arc::clone(&graph_db);
        let ontology_resolver = Arc::clone(&ontology_resolver);
        let mut config = config.clone();
        // Build the graph on the pool the host sized for this run, unless the
        // caller pinned one.
        if config.cpu_pool.is_none() {
            config.cpu_pool = Some(crate::config::CpuPoolHandle(Arc::clone(&ctx.thread_pool)));
        }
        let user_label = user_label_from_ctx(&ctx);
        Box::pin(async move {
            let mut graph_data = if config.graph_schema.is_some() {
                let extracted = extract_dynamic_graphs_from_data(&input, llm, &config).await?;
                attach_dynamic_graphs(&input, extracted, config.chunk_attachment)
            } else {
                // No rank for the extracted nodes: Python's extraction stamp
                // writes none (see `stamp_entity_provenance`).
                build_extracted_graph(
                    &input,
                    llm,
                    graph_db,
                    ontology_resolver,
                    &config,
                    user_label.as_deref(),
                    None,
                )
                .await?
            };
            if config.create_web_page_nodes {
                graph_data.handoff.web_pages =
                    web_page_artifacts(&graph_data.documents, &graph_data.chunks);
            }
            // Every entity is stamped before anything is written, so its graph
            // node, ledger row and vector payload all carry the stamp — the
            // ontology-derived ones too, which graph building does not
            // pre-stamp (Python stamps every constructed DataPoint,
            // `extract_graph_from_data.py:213-223`).
            stamp_entity_provenance(
                &mut graph_data.entities,
                EXTRACT_GRAPH_TASK_NAME,
                user_label.as_deref(),
            );
            for attributed in &mut graph_data.dynamic_graphs {
                for node in &mut attributed.graph.nodes {
                    stamp_provenance(
                        &mut node.base,
                        COGNIFY_PIPELINE_STAMP_NAME,
                        EXTRACT_GRAPH_TASK_NAME,
                        user_label.as_deref(),
                        rank,
                    );
                }
            }
            // Chunks/documents carried forward — idempotent re-stamp keeps
            // their upstream `source_task` intact via the `is_none` guard.
            for chunk in &mut graph_data.chunks {
                stamp_provenance(
                    &mut chunk.base,
                    COGNIFY_PIPELINE_STAMP_NAME,
                    EXTRACT_GRAPH_TASK_NAME,
                    user_label.as_deref(),
                    rank,
                );
            }
            // Backend-produced summaries never pass through
            // `make_summarize_text_task_with_rank`, so their stamp has to
            // happen here. `source_task` is the fused stage's name, as in
            // Python (`run_tasks_base._stamp_provenance` stamps the yielded
            // summaries with `extract_graph_and_summarize`), and both halves
            // of the fused stage share one rank (see
            // `make_extract_graph_and_summarize_task_with_rank`), so the `rank`
            // this factory already has is the right one.
            for summary in &mut graph_data.backend_summaries {
                stamp_provenance(
                    &mut summary.base,
                    COGNIFY_PIPELINE_STAMP_NAME,
                    EXTRACT_GRAPH_AND_SUMMARIZE_TASK_NAME,
                    user_label.as_deref(),
                    rank,
                );
            }
            for doc in &mut graph_data.documents {
                stamp_provenance(
                    &mut doc.base,
                    COGNIFY_PIPELINE_STAMP_NAME,
                    EXTRACT_GRAPH_TASK_NAME,
                    user_label.as_deref(),
                    rank,
                );
            }
            Ok(Box::new(graph_data))
        })
    })
}

/// Build a [`TypedTask`] that summarizes text chunks via LLM.
///
/// Reads the *same* [`ExtractedChunks`] graph extraction reads, so the two can
/// be fused by [`make_extract_graph_and_summarize_task`]. On its own it is not
/// a pipeline stage any more — nothing downstream consumes a bare
/// [`SummarizedChunks`] — but it stays public so a custom pipeline can run the
/// two halves as separate stages (independent retry boundaries, say) and merge
/// them itself.
///
/// # Its sibling is the graph-extraction branch
///
/// Exactly two pairings are supported, and both put this task alongside
/// [`extract_graph_from_data`]: fused by
/// [`make_extract_graph_and_summarize_task`], or run as a separate stage
/// next to [`make_extract_graph_task`].
///
/// Pairing it with anything *else* is only safe while
/// [`CognifyConfig::graph_backend`] is `None` or its backend does not
/// summarize. A summarizing backend switches the LLM summarizer off for the
/// whole run — [`summarize_text`] returns nothing by design, because the
/// backend produces the summaries inside the extraction branch — so a pipeline
/// that configures one and then omits that branch produces no summaries at all
/// and logs a single `info!` about delegating them to a backend it never ran.
/// The earlier wording here advertised "fuse it against a different sibling"
/// without that caveat; it is withdrawn. If the sibling is not extraction,
/// leave `graph_backend` unset on the config this task is built from.
///
/// In-body provenance stamping: stamps every emitted `TextSummary` with
/// `source_task = "extract_graph_and_summarize"`, as Python does. Nothing
/// else is stamped here: the carried-forward chunks, documents and entities
/// this used to walk all belong to the sibling branch now, and every one of
/// those stamps was already an idempotent no-op — upstream stages had filled
/// the same fields in, under the same pipeline name, the same user label and
/// the same rank 3.
pub fn make_summarize_text_task(
    llm: Arc<dyn Llm>,
    config: CognifyConfig,
) -> TypedTask<ExtractedChunks, SummarizedChunks> {
    make_summarize_text_task_with_rank(llm, config, SUMMARIZE_TEXT_TASK_RANK)
}

/// [`make_summarize_text_task`] with a caller-chosen `topological_rank`.
pub fn make_summarize_text_task_with_rank(
    llm: Arc<dyn Llm>,
    config: CognifyConfig,
    rank: i32,
) -> TypedTask<ExtractedChunks, SummarizedChunks> {
    TypedTask::async_fn(move |input: &ExtractedChunks, ctx| {
        let input = input.clone();
        let llm = Arc::clone(&llm);
        let config = config.clone();
        let user_label = user_label_from_ctx(&ctx);
        Box::pin(async move {
            let mut summarized = summarize_text(&input, llm, &config).await?;
            for summary in &mut summarized.summaries {
                stamp_provenance(
                    &mut summary.base,
                    COGNIFY_PIPELINE_STAMP_NAME,
                    EXTRACT_GRAPH_AND_SUMMARIZE_TASK_NAME,
                    user_label.as_deref(),
                    rank,
                );
            }
            Ok(Box::new(summarized))
        })
    })
}

/// Merge the two halves of the fused extract-and-summarize stage.
///
/// Extraction owns everything structural — chunks, documents, entities, edges,
/// producers and the run's failure history — because it is the branch that
/// writes to the graph and the branch that decides, under
/// [`RollbackScope::FailedItems`], which files survive an abort. Summarization
/// contributes its summaries and its own failures.
///
/// Two things have to be reconciled, both of which the old sequential order got
/// for free:
///
/// 1. **Summaries of excluded chunks.** Summarization no longer sees
///    extraction's post-abort filtering, so it can return a summary for a chunk
///    whose file extraction has just dropped. Keeping it would put a summary in
///    the graph for a file the sweep is about to remove — the partial-file
///    shape invariant I2 exists to prevent — so those summaries are dropped
///    here. Nothing is dropped on the ordinary path, where no chunk is excluded.
/// 2. **Two failure reports.** Both branches started from the same upstream
///    report, but only extraction carried it forward (see
///    [`SummarizedChunks::failures`]), so the merge is
///    [`FailureReport::absorb`] rather than a union.
fn merge_graph_and_summaries(
    graph: ExtractedGraphData,
    summarized: SummarizedChunks,
) -> SummarizedData {
    let surviving_chunks: BTreeSet<Uuid> = graph.chunks.iter().map(|c| c.base.id).collect();
    let mut summaries = summarized.summaries;
    // Backend-produced summaries join the LLM ones here and are filtered by the
    // same surviving-chunk rule below, which is what applies extraction's
    // abort-time exclusions to them. When a backend summarizes, the sibling
    // branch contributed none and this is the entire summary set.
    summaries.extend(graph.backend_summaries);
    let before = summaries.len();
    // `made_from` is set at construction for every summary this stage produces;
    // an unattributable one is kept rather than guessed away.
    summaries.retain(|s| s.made_from.is_none_or(|id| surviving_chunks.contains(&id)));
    if summaries.len() < before {
        info!(
            dropped = before - summaries.len(),
            "Dropped summaries whose chunks graph extraction excluded after an abort"
        );
    }

    // Same exclusion, applied to the ratio numerator. Summarization worked the
    // full chunk list, so it can have failed a chunk of a file extraction has
    // just abandoned, and charging that to `chunk_failure_ratio` would push a
    // `FailedItems` run toward fatal on behalf of work already given up on.
    // Extraction's *own* failed chunks are deliberately not scoped this way —
    // they are excluded from `graph.chunks` precisely because they failed, and
    // they are what the ratio is meant to measure.
    let mut summarization_failures = summarized.failures;
    summarization_failures.retain_failed_chunks(&surviving_chunks);

    let mut failures = graph.failures;
    failures.absorb(&summarization_failures);

    SummarizedData {
        chunks: graph.chunks,
        documents: graph.documents,
        entities: graph.entities,
        timestamps: graph.timestamps,
        edges: graph.edges,
        claimed_existing_edges: graph.claimed_existing_edges,
        handoff: graph.handoff,
        producers: graph.producers,
        dynamic_graphs: graph.dynamic_graphs,
        summaries,
        dataset_id: graph.dataset_id,
        user_id: graph.user_id,
        tenant_id: graph.tenant_id,
        failures,
    }
}

/// Build the fused **task 3**: graph extraction and summarization over the same
/// chunks, concurrently.
///
/// This is Python's `extract_graph_and_summarize`
/// (`cognee/tasks/graph/extract_graph_and_summarize.py:22`), which hands the
/// same `data_chunks` to both and `asyncio.gather`s them. Rust ran them as two
/// sequential pipeline stages and paid `extract + summarize`; measured on the
/// BYOD baseline runs, summarization alone was 20–29 s of a ~70 s cognify. The
/// fused stage costs `max(extract, summarize)`.
///
/// It is also what the `topological_rank` constants have always claimed: both
/// halves are rank **3** precisely because Python has one stage here, and
/// [`CLASSIFY_DOCUMENTS_TASK_RANK`] documents why. The stamps stay split —
/// entities keep `source_task = "extract_graph_from_data"` and summaries are
/// stamped `"extract_graph_and_summarize"` (the stage's name), which is what
/// the cross-SDK provenance parity harness asserts.
///
/// # Concurrency cost
///
/// Both branches dispatch LLM calls at once, so the stage's peak in-flight
/// requests is the sum of the two stage-level `max_parallel_extractions`
/// semaphores rather than one of them. That is the same thing Python's
/// `asyncio.gather` does, and the transport-level `cognee_llm::in_flight`
/// ceiling still bounds the process as a whole. The other cost: under
/// [`RollbackScope::FailedItems`] an abort in
/// extraction no longer stops summarization from having already paid for the
/// excluded files' chunks — see [`merge_graph_and_summaries`].
///
/// # Retries
///
/// One stage is one retry unit, so a `RetryPolicy` that re-runs this task
/// re-dispatches **both** branches, including the one that had already
/// succeeded. That is inert on every shipped path —
/// [`build_cognify_pipeline`] sets no policy and
/// [`RetryPolicy::NoRetry`](cognee_core::RetryPolicy) is the
/// `PipelineBuilder` default, so cognify does not retry tasks at all — and it
/// is what Python does, whose `extract_graph_and_summarize` is likewise a
/// single task. It matters only to an embedder who composes a custom pipeline
/// with `RetryPolicy::Limited`, who should know that the granularity here is
/// the pair: retrying is already expensive at this stage (extraction alone
/// re-issues every extraction call), and fusing widens that to
/// summarization's calls too. A caller who needs independent retry boundaries
/// wants the two halves as separate stages, which is what the
/// [`make_extract_graph_task`] / [`make_summarize_text_task`] pair still
/// offers.
pub fn make_extract_graph_and_summarize_task(
    llm: Arc<dyn Llm>,
    graph_db: Arc<dyn GraphDBTrait>,
    ontology_resolver: Arc<dyn OntologyResolver>,
    db: Arc<dyn RelationalDb>,
    config: CognifyConfig,
) -> TypedTask<ExtractedChunks, SummarizedData> {
    // Both halves take the same rank, because they are one stage — which is
    // also why `EXTRACT_GRAPH_TASK_RANK` and `SUMMARIZE_TEXT_TASK_RANK` are the
    // same number.
    make_extract_graph_and_summarize_task_with_rank(
        llm,
        graph_db,
        ontology_resolver,
        db,
        config,
        EXTRACT_GRAPH_TASK_RANK,
    )
}

/// [`make_extract_graph_and_summarize_task`] with a caller-chosen
/// `topological_rank`.
///
/// One rank for both halves: a custom pipeline that puts this stage somewhere
/// else puts *both* its halves there, so splitting the argument in two would
/// only offer a way to stamp one node type at a position the stage does not
/// occupy.
pub fn make_extract_graph_and_summarize_task_with_rank(
    llm: Arc<dyn Llm>,
    graph_db: Arc<dyn GraphDBTrait>,
    ontology_resolver: Arc<dyn OntologyResolver>,
    db: Arc<dyn RelationalDb>,
    config: CognifyConfig,
    rank: i32,
) -> TypedTask<ExtractedChunks, SummarizedData> {
    let extract = make_extract_graph_task_with_rank(
        Arc::clone(&llm),
        graph_db,
        ontology_resolver,
        db,
        config.clone(),
        rank,
    );
    let summarize = make_summarize_text_task_with_rank(llm, config, rank);
    // ⚠️ `try_parallel` returns on the first branch error and drops the other.
    // Neither branch writes any more — extraction hands everything to the
    // persistence step (`add_data_points`) — so a dropped extraction leaves no
    // partial graph state behind. It would still lose extraction's
    // `FailureReport` and the LLM work already paid for, which is why the
    // summarization branch keeps no reachable error path: `summarize_text`
    // collects every per-chunk failure into its report and returns `Ok`.
    // Anything that can genuinely fail in summarization belongs in its report,
    // not in its `Result`; if that ever stops being possible, this call has to
    // await both branches and reconcile afterwards instead.
    #[allow(
        clippy::expect_used,
        reason = "invariant is upheld by construction — see the message"
    )]
    TypedTask::try_parallel(extract, summarize, |graph, summarized| {
        Ok(Box::new(merge_graph_and_summaries(*graph, *summarized)))
    })
    .expect(
        "both branches are built by this function with TypedTask::async_fn, which is \
         the single-value variant try_parallel accepts",
    )
}

/// Build a [`TypedTask`] that generates embeddings and indexes data points.
///
/// In-body provenance stamping: idempotent re-stamp of every DataPoint
/// in the produced `CognifyResult`. Upstream tasks have already stamped
/// them with their specific `source_task`; this loop only fills in any
/// stragglers (e.g. fresh `EdgeType` entries or DataPoints constructed
/// inside `add_data_points` itself) — the `is_none` guards inside
/// [`stamp_provenance`] keep upstream stamps intact.
pub fn make_add_data_points_task(
    graph_db: Arc<dyn GraphDBTrait>,
    vector_db: Arc<dyn VectorDB>,
    embedding_engine: Arc<dyn EmbeddingEngine>,
    db: Arc<dyn RelationalDb>,
    config: CognifyConfig,
) -> TypedTask<SummarizedData, CognifyResult> {
    make_add_data_points_task_with_rank(
        graph_db,
        vector_db,
        embedding_engine,
        db,
        config,
        ADD_DATA_POINTS_TASK_RANK,
    )
}

/// [`make_add_data_points_task`] with a caller-chosen `topological_rank`.
///
/// `rank` never reaches `result.edge_types`: Python's `index_graph_edges`
/// `EdgeType` objects are never stamped at all, so Rust leaves their rank at
/// the `0` sentinel regardless of this argument (see the parity note at the
/// `edge_types` loop below).
#[allow(clippy::too_many_arguments)]
pub fn make_add_data_points_task_with_rank(
    graph_db: Arc<dyn GraphDBTrait>,
    vector_db: Arc<dyn VectorDB>,
    embedding_engine: Arc<dyn EmbeddingEngine>,
    db: Arc<dyn RelationalDb>,
    config: CognifyConfig,
    rank: i32,
) -> TypedTask<SummarizedData, CognifyResult> {
    TypedTask::async_fn(move |input: &SummarizedData, ctx| {
        let input = input.clone();
        let graph_db = Arc::clone(&graph_db);
        let vector_db = Arc::clone(&vector_db);
        let embedding_engine = Arc::clone(&embedding_engine);
        let db = Arc::clone(&db);
        let config = config.clone();
        let user_label = user_label_from_ctx(&ctx);
        let pipeline_run_id = pipeline_run_id_from_ctx(&ctx);
        Box::pin(async move {
            let result = add_data_points(
                &input,
                graph_db,
                vector_db,
                embedding_engine,
                &*db,
                pipeline_run_id,
                &config,
            )
            .await?;
            finish_persisted_result(result, user_label.as_deref(), rank, &config)
        })
    })
}

/// The `add_data_points` stamp on a saved run's result, then the end-of-run
/// gate: a run its policy judges fatal fails here.
///
/// The gate lives in the task rather than in `cognify()` because the `Err`
/// has to originate *inside* the executor for the run to be written ERRORED —
/// a failure the caller only learns about after `execute` returned would leave
/// a COMPLETED row behind.
fn finish_persisted_result(
    mut result: CognifyResult,
    user_label: Option<&str>,
    rank: i32,
    config: &CognifyConfig,
) -> Result<Box<CognifyResult>, cognee_core::TaskError> {
    for chunk in &mut result.chunks {
        stamp_provenance(
            &mut chunk.base,
            COGNIFY_PIPELINE_STAMP_NAME,
            ADD_DATA_POINTS_TASK_NAME,
            user_label,
            rank,
        );
    }
    stamp_entity_provenance(&mut result.entities, ADD_DATA_POINTS_TASK_NAME, user_label);
    for summary in &mut result.summaries {
        stamp_provenance(
            &mut summary.base,
            COGNIFY_PIPELINE_STAMP_NAME,
            ADD_DATA_POINTS_TASK_NAME,
            user_label,
            rank,
        );
    }
    // `rank = 0` skips the `topological_rank` write. Python's
    // `create_edge_type_datapoints` (`index_graph_edges.py:50`) never routes
    // these `EdgeType` objects through a provenance stamper, so their rank
    // stays at the `0` sentinel; `add_data_points` already pre-stamped the
    // `source_*` keys they need for the `EdgeType_relationship_name` vector
    // payload (gap-05/08 §4.4).
    for edge_type in &mut result.edge_types {
        stamp_provenance(
            &mut edge_type.base,
            COGNIFY_PIPELINE_STAMP_NAME,
            ADD_DATA_POINTS_TASK_NAME,
            user_label,
            0,
        );
    }
    for doc in &mut result.documents_for_dlt {
        stamp_provenance(
            &mut doc.base,
            COGNIFY_PIPELINE_STAMP_NAME,
            ADD_DATA_POINTS_TASK_NAME,
            user_label,
            rank,
        );
    }
    if result.failures.is_fatal(&config.failure_policy()) {
        return Err(Box::new(CognifyError::RunFailed {
            report: Box::new(result.failures),
        }) as cognee_core::TaskError);
    }
    Ok(Box::new(result))
}

/// Build the cognify pipeline's third stage: graph extraction, summarization
/// and `add_data_points` as **one streaming stage** that saves each document
/// as soon as all its results are in (SDK-1694 O4b, see
/// `crate::document_stage`).
///
/// Python runs `extract_graph_and_summarize` and `add_data_points` as two
/// tasks of one pipeline **per data item**, so a data item is saved as soon
/// as it is done; Rust runs one pipeline for the whole run, so the two are one
/// stage here, and the per-item save happens inside it. The stamps are those
/// of the two tasks it replaces, with their own ranks:
///
/// - entities, entity types and custom nodes: `source_task =
///   `[`EXTRACT_GRAPH_TASK_NAME`]; custom nodes get rank `extract_rank`,
///   entities and entity types none (`0`, as Python's extraction stamp; see
///   [`stamp_entity_provenance`]);
/// - summaries: [`EXTRACT_GRAPH_AND_SUMMARIZE_TASK_NAME`], rank `extract_rank`;
/// - anything still unstamped on the result: [`ADD_DATA_POINTS_TASK_NAME`],
///   rank `persist_rank`, and `EdgeType`s with rank 0.
///
/// # Retries
///
/// One stage is one retry unit: a `RetryPolicy` that re-runs it re-sends every
/// call and saves every document again, which the stores take as upserts.
/// [`build_cognify_pipeline`] sets no policy (cognify does not retry tasks).
///
/// The run's CPU pool ([`CognifyConfig::cpu_pool`]) is filled from the task
/// context unless the caller pinned one, as the extraction stage does.
pub fn make_cognify_documents_task(
    llm: Arc<dyn Llm>,
    graph_db: Arc<dyn GraphDBTrait>,
    vector_db: Arc<dyn VectorDB>,
    embedding_engine: Arc<dyn EmbeddingEngine>,
    db: Arc<dyn RelationalDb>,
    ontology_resolver: Arc<dyn OntologyResolver>,
    config: CognifyConfig,
) -> TypedTask<ExtractedChunks, CognifyResult> {
    let (extract_rank, persist_rank) = cognify_documents_task_ranks(&config);
    make_cognify_documents_task_with_ranks(
        llm,
        graph_db,
        vector_db,
        embedding_engine,
        db,
        ontology_resolver,
        config,
        extract_rank,
        persist_rank,
    )
}

/// The `(extract, add_data_points)` ranks [`make_cognify_documents_task`]
/// stamps for `config`.
///
/// Python's cognify task list puts `find_indexed_chunks` between chunking and
/// `extract_graph_and_summarize` when early chunk indexing is on
/// (`get_default_tasks`, `cognify.py:1018-1046`), so its fused task is slot
/// **4** and `add_data_points` slot **5**; with it off they are 3 and 4.
/// Rust indexes the chunks early exactly when [`CognifyConfig::early_indexing`]
/// is set ([`crate::cognify`] sets it from
/// [`CognifyConfig::early_chunk_indexing`]; a pipeline of the caller's own
/// leaves it unset and indexes nothing early), so the ranks follow it.
pub fn cognify_documents_task_ranks(config: &CognifyConfig) -> (i32, i32) {
    if config.early_indexing.is_some() {
        (
            EARLY_INDEXING_EXTRACT_GRAPH_TASK_RANK,
            EARLY_INDEXING_ADD_DATA_POINTS_TASK_RANK,
        )
    } else {
        (EXTRACT_GRAPH_TASK_RANK, ADD_DATA_POINTS_TASK_RANK)
    }
}

/// [`make_cognify_documents_task`] with caller-chosen ranks: `extract_rank`
/// for what extraction and summarization stamp, `persist_rank` for the
/// `add_data_points` stamp. `0` suppresses a rank write.
#[allow(clippy::too_many_arguments)]
pub fn make_cognify_documents_task_with_ranks(
    llm: Arc<dyn Llm>,
    graph_db: Arc<dyn GraphDBTrait>,
    vector_db: Arc<dyn VectorDB>,
    embedding_engine: Arc<dyn EmbeddingEngine>,
    db: Arc<dyn RelationalDb>,
    ontology_resolver: Arc<dyn OntologyResolver>,
    config: CognifyConfig,
    extract_rank: i32,
    persist_rank: i32,
) -> TypedTask<ExtractedChunks, CognifyResult> {
    TypedTask::async_fn(move |input: &ExtractedChunks, ctx| {
        let input = input.clone();
        let stores = crate::document_stage::StageStores {
            llm: Arc::clone(&llm),
            graph_db: Arc::clone(&graph_db),
            vector_db: Arc::clone(&vector_db),
            embedding_engine: Arc::clone(&embedding_engine),
            db: Arc::clone(&db),
            ontology: Arc::clone(&ontology_resolver),
        };
        let mut config = config.clone();
        // Build the graph on the pool the host sized for this run, unless the
        // caller pinned one.
        if config.cpu_pool.is_none() {
            config.cpu_pool = Some(crate::config::CpuPoolHandle(Arc::clone(&ctx.thread_pool)));
        }
        let stamp = crate::document_stage::StageStamp {
            user_label: user_label_from_ctx(&ctx),
            pipeline_run_id: pipeline_run_id_from_ctx(&ctx),
            extract_rank,
        };
        Box::pin(async move {
            let (result, stats) =
                crate::document_stage::run_document_stage(&input, &stores, &config, &stamp).await?;
            debug!(
                peak_unsaved = stats.peak_unsaved,
                cap = config.max_unsaved_documents,
                "cognify: most documents in progress and not yet saved at once"
            );
            finish_persisted_result(result, stamp.user_label.as_deref(), persist_rank, &config)
        })
    })
}

// ---------------------------------------------------------------------------
// Pipeline builder
// ---------------------------------------------------------------------------

/// Build a [`LoaderRegistry`] with the default text/pdf/csv loaders plus any
/// feature-gated media loaders that have the required handles available.
///
/// Used by [`build_cognify_pipeline`].
// `llm` is consumed only by the image loader; when that feature is off it is
// genuinely unused.
#[cfg_attr(not(feature = "image-loader"), allow(unused_variables))]
fn build_loader_registry(llm: &Arc<dyn Llm>, config: &CognifyConfig) -> LoaderRegistry {
    #[allow(unused_mut)]
    let mut registry =
        LoaderRegistry::default_registry_with_max_extracted_bytes(config.max_extracted_bytes);
    #[cfg(feature = "image-loader")]
    registry.register("image", Arc::new(ImageLoader::new(Arc::clone(llm))));
    #[cfg(feature = "audio-loader")]
    if let Some(ref transcriber_handle) = config.transcriber {
        registry.register(
            "audio",
            Arc::new(AudioLoader::new(Arc::clone(&transcriber_handle.0))),
        );
    }
    registry
}

/// [`CognifyConfig::chunker`] for the chunk stage.
///
/// `cognify()` validates the config first, so there this cannot fail. A caller
/// that builds the pipeline from an unvalidated config gets a chunker that
/// fails every document with the configuration error — never a silent fallback
/// to the default chunker.
fn resolve_chunker(config: &CognifyConfig) -> Option<Arc<dyn Chunker>> {
    if config.custom_chunker.is_none()
        && config.chunk_strategy == crate::config::ChunkStrategy::Overlap
        && config.chunk_overlap_ratio == 0.0
    {
        // Python's default ratio too, but then nothing overlaps: the chunks are
        // cut like the paragraph chunker's. The ratio is code-only
        // (`CognifyConfig::with_chunk_overlap_ratio`), so say so once per run.
        warn!(
            "chunk_strategy OVERLAP with chunk_overlap_ratio 0.0: chunks will not overlap \
             (set it with CognifyConfig::with_chunk_overlap_ratio)"
        );
    }
    match config.chunker() {
        Ok(chunker) => chunker,
        Err(e) => Some(Arc::new(InvalidChunker(e.to_string()))),
    }
}

/// Stand-in for a chunker whose configuration did not validate.
struct InvalidChunker(String);

impl Chunker for InvalidChunker {
    fn chunker_id(&self) -> &str {
        ""
    }

    fn chunk(
        &self,
        _text: &str,
        _ctx: &ChunkContext<'_>,
    ) -> Result<Vec<DocumentChunk>, cognee_chunking::ChunkingError> {
        Err(cognee_chunking::ChunkingError::InvalidConfig(
            self.0.clone(),
        ))
    }
}

/// Build a complete cognify [`Pipeline`]:
/// [`CognifyInput`] → route → classify → chunk → (extract_graph ‖ summarize)
/// → add_data_points → [`CognifyResult`].
///
/// The route task runs every code-routed item (a code repository manifest, a
/// code file) down its code graph route and hands only the standard items to
/// classify, as [`cognify`] does for a run that has code items, so a caller
/// that builds the pipeline itself never sends a manifest down the LLM path.
/// A legacy per-row DLT record fails the run there
/// ([`CognifyRouteError::LegacyDltRecord`](crate::routing::CognifyRouteError::LegacyDltRecord)).
///
/// The fourth stage runs graph extraction and summarization concurrently over
/// the same chunks — see [`make_extract_graph_and_summarize_task`].
///
/// The `user_id` and `tenant_id` parameters are threaded through all pipeline
/// stages and included as metadata on vector points and graph nodes.
///
/// For composable pipeline-based execution (with concurrency, retry, progress
/// tracking, etc.), pass the result to [`cognee_core::execute`].
#[allow(clippy::too_many_arguments)]
pub fn build_cognify_pipeline(
    storage: Arc<dyn StorageTrait>,
    graph_db: Arc<dyn GraphDBTrait>,
    vector_db: Arc<dyn VectorDB>,
    embedding_engine: Arc<dyn EmbeddingEngine>,
    llm: Arc<dyn Llm>,
    db: Arc<dyn RelationalDb>,
    ontology_resolver: Arc<dyn OntologyResolver>,
    config: CognifyConfig,
) -> Pipeline {
    let mut pipeline = build_standard_cognify_pipeline(
        Arc::clone(&storage),
        Arc::clone(&graph_db),
        vector_db,
        embedding_engine,
        llm,
        Arc::clone(&db),
        ontology_resolver,
        config.clone(),
    );
    // `build_standard_cognify_pipeline` always names its classify task, so
    // this cannot fail; were it ever to, the plain pipeline is returned (code
    // items then fail in classify) rather than panicking in a builder.
    // The items are not known yet: the task keeps the CODE_REPO route's name.
    if let Err(error) = add_code_routes(
        &mut pipeline,
        storage,
        graph_db,
        db,
        &config,
        EXTRACT_CODE_REPO_GRAPH_TASK_NAME,
    ) {
        tracing::error!(%error, "build_cognify_pipeline: the code routes could not be added");
    }
    pipeline
}

/// Put the code routes in front of a standard cognify pipeline: the route
/// task runs the code-routed items and the classify task takes its routed
/// input, which carries the code routes' report into the standard stages'.
/// The route task is named `task_name` (see [`code_routes_task_name`]).
///
/// # Errors
///
/// [`CognifyError::ContextBuild`] when `pipeline` has no classify task.
fn add_code_routes(
    pipeline: &mut Pipeline,
    storage: Arc<dyn StorageTrait>,
    graph_db: Arc<dyn GraphDBTrait>,
    db: Arc<dyn RelationalDb>,
    config: &CognifyConfig,
    task_name: &'static str,
) -> Result<(), CognifyError> {
    let classify = pipeline
        .tasks
        .iter_mut()
        .find(|task| task.name.as_deref() == Some(CLASSIFY_DOCUMENTS_TASK_NAME))
        .ok_or_else(|| {
            CognifyError::ContextBuild(
                "the cognify pipeline has no classify task to route into".to_string(),
            )
        })?;
    classify.task = cognee_core::TaskInfo::from(make_classify_routed_documents_task(
        CLASSIFY_DOCUMENTS_TASK_RANK,
        config.failure_policy(),
    ))
    .task;
    pipeline.tasks.insert(
        0,
        cognee_core::TaskInfo::from(code_routes_task(
            storage,
            graph_db,
            db,
            config.code_graph.clone(),
            config.failure_policy(),
            CodeRepoLoadMode::Dataset,
            // cognify builds code graphs graph-only, as Python's CODE_REPO
            // route does (`graph_only=True`).
            None,
            config.completion.clone(),
        ))
        .with_name(task_name),
    );
    Ok(())
}

/// The standard cognify pipeline, without the code routes:
/// [`CognifyInput`] → classify → chunk → (extract_graph ‖ summarize) →
/// add_data_points → [`CognifyResult`]. [`cognify`] runs it as it is for a
/// run of standard items only.
#[allow(clippy::too_many_arguments)]
fn build_standard_cognify_pipeline(
    storage: Arc<dyn StorageTrait>,
    graph_db: Arc<dyn GraphDBTrait>,
    vector_db: Arc<dyn VectorDB>,
    embedding_engine: Arc<dyn EmbeddingEngine>,
    llm: Arc<dyn Llm>,
    // Non-optional: every stage that puts an artifact in the graph or vector
    // store records its ownership first, so a databaseless persistence stage is
    // a shape the pipeline cannot be built in. `cognify()` already requires a
    // connection, and every binding routes through it.
    db: Arc<dyn RelationalDb>,
    ontology_resolver: Arc<dyn OntologyResolver>,
    config: CognifyConfig,
) -> Pipeline {
    let loader_registry = Arc::new(build_loader_registry(&llm, &config));
    PipelineBuilder::new_with_task(
        COGNIFY_PIPELINE_STAMP_NAME,
        make_classify_documents_task(config.failure_policy()),
    )
    .with_first_task_name(CLASSIFY_DOCUMENTS_TASK_NAME)
    .add_task_named(
        make_extract_chunks_task(
            storage,
            config.chunk_size(),
            config.token_counter_kind.clone(),
            config.token_count_mode,
            // Still `Option`: the chunk stage uses the connection for
            // incremental-loading bookkeeping, not for writing artifacts,
            // so it is not part of this invariant.
            Some(Arc::clone(&db)),
            loader_registry,
            config.failure_policy(),
            resolve_chunker(&config),
        ),
        EXTRACT_CHUNKS_TASK_NAME,
    )
    .add_task_named(
        make_cognify_documents_task(
            llm,
            graph_db,
            vector_db,
            embedding_engine,
            db,
            ontology_resolver,
            config,
        ),
        COGNIFY_DOCUMENTS_TASK_NAME,
    )
    .with_name(COGNIFY_PIPELINE_STAMP_NAME)
    .build()
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code — panics are acceptable failures"
)]
mod tests {
    use super::*;
    use crate::graph_integration::expand_with_nodes_and_edges;
    use cognee_models::{DataPoint, Entity, EntityType};
    use cognee_storage::MockStorage;

    /// A data item stamped with `system_metadata.source = <source>`, or a
    /// standard one.
    fn routed_item(source: Option<&str>) -> Data {
        let mut builder = Data::builder(
            Uuid::new_v4(),
            "item",
            "/storage/item",
            "file:///item",
            "py",
            "text/x-python",
            "hash",
            Uuid::new_v4(),
        );
        if let Some(source) = source {
            builder = builder.system_metadata(json!({ "source": source }).to_string());
        }
        builder.build()
    }

    /// SDK-1703: the code routes task is named after the route that ran.
    #[test]
    fn the_code_routes_task_is_named_after_the_route_that_ran() {
        let file = || routed_item(Some("code"));
        let repo = || routed_item(Some("code_repo"));
        let standard = || routed_item(None);
        let cases: &[(&str, Vec<Data>, &str)] = &[
            (
                "file only",
                vec![file(), file()],
                EXTRACT_CODE_FILES_GRAPH_TASK_NAME,
            ),
            (
                "files beside documents",
                vec![standard(), file()],
                EXTRACT_CODE_FILES_GRAPH_TASK_NAME,
            ),
            ("repo only", vec![repo()], EXTRACT_CODE_REPO_GRAPH_TASK_NAME),
            (
                "repo beside documents",
                vec![repo(), standard()],
                EXTRACT_CODE_REPO_GRAPH_TASK_NAME,
            ),
            (
                "mixed",
                vec![file(), repo()],
                EXTRACT_CODE_REPO_GRAPH_TASK_NAME,
            ),
            (
                "no code item",
                vec![standard()],
                EXTRACT_CODE_REPO_GRAPH_TASK_NAME,
            ),
        ];
        for (case, items, expected) in cases {
            assert_eq!(code_routes_task_name(items), *expected, "{case}");
        }
        assert_eq!(
            EXTRACT_CODE_FILES_GRAPH_TASK_NAME,
            "extract_code_files_graph"
        );
        assert_eq!(EXTRACT_CODE_REPO_GRAPH_TASK_NAME, "extract_code_repo_graph");
    }

    /// SDK-1703: the pipeline's first task carries the name it is given
    /// (what `cognify()` passes from [`code_routes_task_name`]), and the
    /// public builder, which runs before the items are known, keeps
    /// `extract_code_repo_graph`.
    #[tokio::test]
    async fn the_code_routes_task_takes_the_route_name_in_the_pipeline() {
        use cognee_database::{connect, initialize};
        use cognee_embedding::MockEmbeddingEngine;
        use cognee_ontology::NoOpOntologyResolver;
        use cognee_test_utils::{MockLlm, MockVectorDB};

        let db = connect("sqlite::memory:").await.expect("connect");
        initialize(&db).await.expect("migrate");
        let db: Arc<dyn RelationalDb> = Arc::new(db);
        let storage: Arc<dyn StorageTrait> = Arc::new(MockStorage::new());
        let graph_db: Arc<dyn GraphDBTrait> = Arc::new(cognee_graph::MockGraphDB::new());
        let build = || {
            build_standard_cognify_pipeline(
                Arc::clone(&storage),
                Arc::clone(&graph_db),
                Arc::new(MockVectorDB::new()),
                Arc::new(MockEmbeddingEngine::new(8)),
                Arc::new(MockLlm::new(vec![])),
                Arc::clone(&db),
                Arc::new(NoOpOntologyResolver::new()),
                CognifyConfig::default(),
            )
        };
        let first_task = |pipeline: &Pipeline| pipeline.tasks[0].name.clone();

        for items in [
            vec![routed_item(Some("code"))],
            vec![routed_item(Some("code_repo"))],
            vec![routed_item(Some("code")), routed_item(Some("code_repo"))],
        ] {
            let mut pipeline = build();
            add_code_routes(
                &mut pipeline,
                Arc::clone(&storage),
                Arc::clone(&graph_db),
                Arc::clone(&db),
                &CognifyConfig::default(),
                code_routes_task_name(&items),
            )
            .unwrap();
            assert_eq!(
                first_task(&pipeline).as_deref(),
                Some(code_routes_task_name(&items))
            );
            assert_eq!(
                pipeline.tasks[1].name.as_deref(),
                Some(CLASSIFY_DOCUMENTS_TASK_NAME)
            );
        }

        let public = build_cognify_pipeline(
            Arc::clone(&storage),
            Arc::clone(&graph_db),
            Arc::new(MockVectorDB::new()),
            Arc::new(MockEmbeddingEngine::new(8)),
            Arc::new(MockLlm::new(vec![])),
            Arc::clone(&db),
            Arc::new(NoOpOntologyResolver::new()),
            CognifyConfig::default(),
        );
        assert_eq!(
            first_task(&public).as_deref(),
            Some(EXTRACT_CODE_REPO_GRAPH_TASK_NAME)
        );
    }

    /// SDK-1694 review: a block boundary is counted over all of a data item's
    /// chunks, DLT rows included, as Python batches them before extraction
    /// drops the rows.
    #[test]
    fn graph_units_count_blocks_over_every_chunk_of_a_data_item() {
        let doc = Uuid::new_v4();
        let chunks: Vec<DocumentChunk> = (0..4)
            .map(|index| {
                let mut chunk = DocumentChunk::new(
                    Uuid::new_v4(),
                    format!("chunk {index}"),
                    1,
                    index,
                    "sentence_end".to_string(),
                    doc,
                );
                if index % 2 == 0 {
                    chunk.base.data_type = cognee_models::DLT_ROW_TYPE.to_string();
                }
                chunk
            })
            .collect();
        // Only the text chunks (positions 1 and 3) have graphs.
        let graphs: Vec<(Uuid, KnowledgeGraph)> = [1, 3]
            .iter()
            .map(|&i| {
                (
                    chunks[i].base.id,
                    KnowledgeGraph {
                        nodes: vec![],
                        edges: vec![],
                    },
                )
            })
            .collect();

        let units = graph_units(&chunks, 2, graphs.clone());
        let ids: Vec<Vec<Uuid>> = units
            .iter()
            .map(|unit| unit.iter().map(|(chunk, _)| *chunk).collect())
            .collect();
        assert_eq!(ids, [vec![chunks[1].base.id], vec![chunks[3].base.id]]);

        // Counting over the text chunks alone would put both in one block.
        let text_only: Vec<DocumentChunk> =
            chunks.iter().filter(|c| !c.is_dlt_row()).cloned().collect();
        assert_eq!(graph_units(&text_only, 2, graphs).len(), 1);
    }

    /// SDK-1694: the extraction stage's output order is the same from run to
    /// run, not hash order.
    #[tokio::test]
    async fn extraction_output_order_is_stable_across_runs() {
        use cognee_ontology::NoOpOntologyResolver;
        use cognee_test_utils::MockLlm;

        let names: Vec<String> = (0..40).map(|i| format!("Entity {i}")).collect();
        let canned = json!({
            "nodes": names.iter().map(|name| json!({
                "id": name, "name": name, "type": "Thing", "description": ""
            })).collect::<Vec<_>>(),
            "edges": names.windows(2).map(|pair| json!({
                "source_node_id": pair[0], "target_node_id": pair[1],
                "relationship_name": "next"
            })).collect::<Vec<_>>()
        })
        .to_string();
        let dataset_id = Uuid::new_v4();
        let doc = Uuid::new_v4();
        let input = ExtractedChunks {
            chunks: vec![test_chunk(Uuid::new_v4(), doc, "Forty things in a row.")],
            documents: vec![test_document_with_metadata(doc, None)],
            dataset_id,
            user_id: Some(Uuid::new_v4()),
            tenant_id: None,
            failures: FailureReport::default(),
        };

        let mut runs = Vec::new();
        for _ in 0..2 {
            let db = ledger_db(dataset_id).await;
            let result = extract_graph_from_data(
                &input,
                Arc::new(MockLlm::new(vec![canned.clone()])),
                Arc::new(cognee_graph::MockGraphDB::new()),
                Arc::new(NoOpOntologyResolver::new()),
                &db,
                Some(Uuid::new_v4()),
                &CognifyConfig::default(),
                None,
                None,
            )
            .await
            .unwrap();
            let nodes: Vec<Uuid> = result.entities.iter().map(|p| p.entity.base.id).collect();
            let edges: Vec<(Uuid, Uuid, String)> =
                result.edges.iter().map(GraphEdgePair::dedup_key).collect();
            runs.push((nodes, edges));
        }

        assert_eq!(runs[0], runs[1]);
        let declared: Vec<Uuid> = names.iter().map(|name| Entity::id_for(name)).collect();
        assert_eq!(runs[0].0, declared, "entities in declaration order");
    }

    /// The same through `extract_graph_from_data`: one document whose DLT
    /// rows and text chunks interleave past `chunks_per_batch`. Its two text
    /// chunks fall in different blocks, so each block's type for the entity
    /// is kept; counting blocks over the text chunks alone would merge them
    /// and keep only the first.
    #[tokio::test]
    async fn extraction_counts_blocks_over_dlt_rows_too() {
        use cognee_ontology::NoOpOntologyResolver;
        use cognee_test_utils::MockLlm;

        let dataset_id = Uuid::new_v4();
        let doc = Uuid::new_v4();
        let chunks: Vec<DocumentChunk> = (0..4)
            .map(|index| {
                let mut chunk = test_chunk(Uuid::new_v4(), doc, &format!("Apple, chunk {index}."));
                chunk.chunk_index = index;
                if index % 2 == 0 {
                    chunk.base.data_type = cognee_models::DLT_ROW_TYPE.to_string();
                }
                chunk
            })
            .collect();
        let apple = |kind: &str| {
            json!({
                "nodes": [{"id": "apple", "name": "Apple", "type": kind, "description": ""}],
                "edges": []
            })
            .to_string()
        };
        let input = ExtractedChunks {
            chunks,
            documents: vec![test_document_with_metadata(doc, None)],
            dataset_id,
            user_id: Some(Uuid::new_v4()),
            tenant_id: None,
            failures: FailureReport::default(),
        };
        let db = ledger_db(dataset_id).await;
        let config = CognifyConfig::default()
            .with_chunks_per_batch(2)
            // One call at a time, so the canned answers go out in chunk order.
            .with_max_parallel_extractions(1);

        let result = extract_graph_from_data(
            &input,
            Arc::new(MockLlm::new(vec![apple("Company"), apple("Fruit")])),
            Arc::new(cognee_graph::MockGraphDB::new()),
            Arc::new(NoOpOntologyResolver::new()),
            &db,
            Some(Uuid::new_v4()),
            &config,
            None,
            None,
        )
        .await
        .unwrap();

        let pair = result
            .entities
            .iter()
            .find(|pair| pair.entity.name == "apple")
            .unwrap();
        let types: Vec<&str> = pair.entity_types().map(|t| t.name.as_str()).collect();
        assert_eq!(types, ["company", "fruit"]);
    }

    struct ValidatingDynamicLlm;

    #[async_trait::async_trait]
    impl Llm for ValidatingDynamicLlm {
        async fn generate(
            &self,
            _messages: Vec<Message>,
            _options: Option<GenerationOptions>,
        ) -> cognee_llm::LlmResult<cognee_llm::GenerationResponse> {
            unreachable!("dynamic extraction only uses structured output")
        }

        async fn create_structured_output_with_messages_raw(
            &self,
            _messages: Vec<Message>,
            _json_schema: &serde_json::Value,
            _options: Option<GenerationOptions>,
        ) -> cognee_llm::LlmResult<serde_json::Value> {
            panic!("dynamic extraction must use the validated raw path")
        }

        async fn create_structured_output_with_messages_raw_validated(
            &self,
            _messages: Vec<Message>,
            _json_schema: &serde_json::Value,
            _options: Option<GenerationOptions>,
            validator: cognee_llm::llm_trait::StructuredOutputValidator<'_>,
        ) -> cognee_llm::LlmResult<serde_json::Value> {
            assert!(validator(&json!({})).is_err());
            let answer = json!({"name": "Alice"});
            validator(&answer).expect("valid answer should pass the retry validator");
            Ok(answer)
        }

        fn model(&self) -> &str {
            "validating-dynamic-test"
        }
    }

    #[tokio::test]
    async fn dynamic_extraction_threads_materialization_into_llm_retries() {
        let document_id = Uuid::new_v4();
        let input = ExtractedChunks {
            chunks: vec![test_chunk(Uuid::new_v4(), document_id, "Alice")],
            documents: Vec::new(),
            dataset_id: Uuid::new_v4(),
            user_id: None,
            tenant_id: None,
            failures: FailureReport::default(),
        };
        let config = CognifyConfig::default().with_graph_schema(json!({
            "title": "Person",
            "type": "object",
            "properties": {"name": {"type": "string"}},
            "required": ["name"]
        }));
        let result =
            extract_dynamic_graphs_from_data(&input, Arc::new(ValidatingDynamicLlm), &config)
                .await
                .expect("valid repaired answer should be accepted");
        assert_eq!(result.graphs.len(), 1);
        assert!(result.failures.is_empty());
    }

    /// SDK-778: retrieval texts that differ only in case, spacing or
    /// apostrophes collapse onto one `EdgeType` point id, and the counts of
    /// every spelling must be **summed** onto the survivor.
    ///
    /// Before the producer-side fold, `edge_type_counts` was a
    /// `HashMap<String, i32>` keyed on the raw text, so these five spellings
    /// produced five DataPoints carrying one identical UUID. pgvector aborted
    /// the batch outright (SQLSTATE 21000) and every other backend kept exactly
    /// one of them, leaving `number_of_edges` holding that spelling's share —
    /// `3`, `2`, `4`, `1` or `5` depending on iteration order — instead of the
    /// true `15`.
    #[test]
    fn edge_types_fold_on_derived_id_and_sum_counts() {
        let dataset = Uuid::new_v4();
        let mut texts: Vec<String> = Vec::new();
        for (text, count) in [
            ("is a", 3),
            ("Is A", 2),
            ("is_a", 4),
            ("IS  A", 1), // two spaces: normalizes to `is__a`, a *different* id
            ("Is a", 5),
        ] {
            for _ in 0..count {
                texts.push(text.to_string());
            }
        }

        let edge_types = build_edge_types(texts, dataset);

        // `is a` / `Is A` / `is_a` / `Is a` all normalize to `is_a`; the
        // double-spaced spelling normalizes to `is__a` and stays separate.
        assert_eq!(
            edge_types.len(),
            2,
            "expected one EdgeType per derived id, got {:?}",
            edge_types
                .iter()
                .map(|et| (et.relationship_name.as_str(), et.count()))
                .collect::<Vec<_>>()
        );

        let folded = edge_types
            .iter()
            .find(|et| et.base.id == EdgeType::deterministic_id("is a"))
            .expect("the four `is_a` spellings must produce exactly one EdgeType");
        assert_eq!(
            folded.count(),
            3 + 2 + 4 + 5,
            "number_of_edges must be the sum over every spelling that collapses \
             onto this id, not one spelling's share"
        );

        let distinct = edge_types
            .iter()
            .find(|et| et.base.id == EdgeType::deterministic_id("IS  A"))
            .expect("a text that normalizes differently keeps its own EdgeType");
        assert_eq!(distinct.count(), 1);

        // No id may repeat: the whole vec goes into one `index_points` batch,
        // and pgvector writes that as a single multi-row upsert.
        let mut ids: Vec<Uuid> = edge_types.iter().map(|et| et.base.id).collect();
        ids.sort();
        let distinct_ids = ids.len();
        ids.dedup();
        assert_eq!(ids.len(), distinct_ids, "an id repeated within one batch");
    }

    /// The surviving spelling must be picked deterministically, so the
    /// persisted `relationship_name` — and therefore the embedded vector of the
    /// `EdgeType_relationship_name` row — is reproducible across runs over
    /// identical input. `HashMap` iteration order would not be.
    #[test]
    fn edge_type_fold_picks_a_deterministic_surviving_text() {
        let dataset = Uuid::new_v4();
        let spellings = ["Is A", "is a", "IS_A", "is_A"];

        // Every permutation of arrival order must yield the same survivor.
        let mut survivors: HashSet<String> = HashSet::new();
        for rotation in 0..spellings.len() {
            let texts: Vec<String> = (0..spellings.len())
                .map(|i| spellings[(i + rotation) % spellings.len()].to_string())
                .collect();
            let edge_types = build_edge_types(texts, dataset);
            assert_eq!(edge_types.len(), 1);
            survivors.insert(edge_types[0].relationship_name.clone());
            assert_eq!(edge_types[0].count(), 4);
        }

        assert_eq!(
            survivors.len(),
            1,
            "arrival order changed the persisted relationship_name: {survivors:?}"
        );
        // Lexicographically smallest, mirroring `edge_reindex`'s cursor order.
        assert_eq!(
            survivors.iter().next().map(String::as_str),
            Some("IS_A"),
            "the survivor must be the lexicographically first spelling"
        );
    }

    /// Blank retrieval texts are dropped rather than counted, matching Python's
    /// `create_edge_type_datapoints` (`if edge_text:`).
    #[test]
    fn edge_type_fold_drops_blank_texts() {
        let dataset = Uuid::new_v4();
        let texts = vec![
            String::new(),
            "knows".to_string(),
            String::new(),
            "knows".to_string(),
        ];
        let edge_types = build_edge_types(texts, dataset);
        assert_eq!(edge_types.len(), 1);
        assert_eq!(edge_types[0].count(), 2);
    }

    /// Provenance edge ids must be derived from *sanitized* edge text.
    ///
    /// Python's `upsert_edges`
    /// (`cognee/modules/graph/methods/upsert_edges.py:41-66`) derives its uuid5
    /// id from `sanitized_edge_text`, and so must Rust: a `contains` edge whose
    /// `edge_text` carried a NUL would otherwise hash under text no store ever
    /// holds, so re-running the same corpus would not land on the same row.
    /// (The Rust id also folds in `data_id` and therefore never equals Python's
    /// — see [`provenance_edge_id`]. What is shared is *which text* is hashed.)
    ///
    /// The slug is a weaker claim and is asserted as such. Rust uses
    /// `triplet_slug(source, edge_text, target)` while Python uses
    /// `generate_edge_id(sanitized_edge_text)`, which takes no node ids at all —
    /// a pre-existing formula divergence this change neither introduces nor
    /// fixes. All that is pinned below is that Rust's slug reads the same
    /// sanitized text as Rust's id, so the two cannot disagree with each other.
    ///
    /// The second assertion is the load-bearing one: it proves the strip
    /// actually changes the hash, so removing the `sanitize_string` call in
    /// `upsert_provenance` cannot be a no-op that slips through review.
    #[test]
    fn provenance_edge_ids_derive_from_sanitized_text() {
        let tenant = Some(Uuid::new_v4());
        let user = Uuid::new_v4();
        let dataset = Uuid::new_v4();
        let source = Uuid::new_v4();
        let target = Uuid::new_v4();

        let data = Uuid::new_v4();

        let dirty = "Document chunk mentions Ali\u{0}ce";
        let clean = "Document chunk mentions Alice";

        assert_eq!(
            provenance_edge_id(
                tenant,
                user,
                dataset,
                data,
                source,
                &sanitize_string(dirty.to_string()),
                target
            ),
            provenance_edge_id(tenant, user, dataset, data, source, clean, target),
            "sanitizing before hashing must reproduce the id Python derives"
        );
        assert_eq!(
            triplet_slug(source, &sanitize_string(dirty.to_string()), target),
            triplet_slug(source, clean, target),
            "Rust's slug must read the same sanitized text as its id"
        );

        assert_ne!(
            provenance_edge_id(tenant, user, dataset, data, source, dirty, target),
            provenance_edge_id(tenant, user, dataset, data, source, clean, target),
            "hashing raw text must differ — otherwise this guard proves nothing"
        );
    }

    /// The structural-edge branch of `upsert_provenance` must follow the same
    /// convention as the semantic branch above.
    ///
    /// It used not to: it derived `provenance_edge_id` and `edge_slug` from the
    /// raw `rel_name` while `conversions.rs` sanitized `relationship_name` on
    /// the way to the database — the opposite convention from the loop directly
    /// above it. Python has no such split: every edge goes through the one
    /// `upsert_edges`, which feeds `sanitized_edge_text` into both its uuid5 and
    /// `generate_edge_id`.
    #[test]
    fn structural_edge_ids_derive_from_sanitized_rel_name() {
        let tenant = Some(Uuid::new_v4());
        let user = Uuid::new_v4();
        let dataset = Uuid::new_v4();
        let source = Uuid::new_v4();
        let target = Uuid::new_v4();

        let dirty = "is\u{0}_part_of";
        let clean = "is_part_of";

        assert_eq!(
            provenance_edge_id(
                tenant,
                user,
                dataset,
                Uuid::nil(),
                source,
                &sanitize_str(dirty),
                target
            ),
            provenance_edge_id(tenant, user, dataset, Uuid::nil(), source, clean, target),
            "a structural edge's id must be derived from the sanitized name"
        );
        assert_eq!(
            edge_slug(&sanitize_str(dirty)),
            edge_slug(clean),
            "a structural edge's slug must read the same sanitized name as its id"
        );

        assert_ne!(
            edge_slug(dirty),
            edge_slug(clean),
            "hashing the raw name must differ — otherwise this guard proves nothing"
        );
    }

    /// [`producing_data_ids`] deduplicates on the way *out*, not on the way
    /// into the database. Two chunks of one file are two producers but one
    /// data item, and the row id formulas would mint the same primary key
    /// twice for them.
    ///
    /// Asserted on the return value, deliberately. `upsert_nodes_on` /
    /// `upsert_edges_on` collapse duplicates only *within* one
    /// `PROVENANCE_INSERT_BATCH` chunk, so a test that reads the rows back
    /// measures their dedup rather than this function's, and stays green
    /// against a duplicate pair that straddles a batch boundary — the latent
    /// bug at scale the doc comment names.
    #[test]
    fn producing_data_ids_deduplicates_and_keeps_first_seen_order() {
        let file_a = Uuid::new_v4();
        let file_b = Uuid::new_v4();
        let first_of_a = Uuid::new_v4();
        let only_of_b = Uuid::new_v4();
        let second_of_a = Uuid::new_v4();
        let third_of_a = Uuid::new_v4();

        let chunk_data_map: HashMap<Uuid, Uuid> = [
            (first_of_a, file_a),
            (only_of_b, file_b),
            (second_of_a, file_a),
            (third_of_a, file_a),
        ]
        .into_iter()
        .collect();

        assert_eq!(
            producing_data_ids(
                &[first_of_a, only_of_b, second_of_a, third_of_a],
                &chunk_data_map,
            ),
            vec![file_a, file_b],
            "one entry per data item, in first-seen order — three chunks of \
             one file are one owner"
        );

        // A chunk nobody mapped contributes no owner at all, rather than a nil
        // placeholder the delete path would never reproduce.
        assert!(
            producing_data_ids(&[Uuid::new_v4()], &chunk_data_map).is_empty(),
            "an unmapped chunk names no data item"
        );
    }

    #[test]
    fn test_classify_documents_empty() {
        let input = CognifyInput {
            data_items: vec![],
            dataset_id: Uuid::new_v4(),
            user_id: None,
            tenant_id: None,
        };
        let result = classify_documents(&input, FailurePolicy::default()).unwrap();
        assert!(result.documents.is_empty());
    }

    #[test]
    fn test_classify_documents_text_data() {
        let data = Data::builder(
            Uuid::new_v4(),
            "test.txt",
            "/storage/test.txt",
            "text://test",
            "txt",
            "text/plain",
            "hash123",
            Uuid::new_v4(),
        )
        .build();

        let input = CognifyInput {
            data_items: vec![data],
            dataset_id: Uuid::new_v4(),
            user_id: None,
            tenant_id: None,
        };
        let result = classify_documents(&input, FailurePolicy::default()).unwrap();
        assert_eq!(result.documents.len(), 1);
    }

    /// Markdown is cognified as text, exactly as Python does it.
    #[test]
    fn markdown_is_classified_as_text_like_python() {
        let markdown = Data::builder(
            Uuid::new_v4(),
            "README.md",
            "/storage/README.md",
            "file://README.md",
            "md",
            "text/markdown",
            "hash-md",
            Uuid::new_v4(),
        )
        .build();
        let markdown_id = markdown.id;

        let input = CognifyInput {
            data_items: vec![markdown],
            dataset_id: Uuid::new_v4(),
            user_id: None,
            tenant_id: None,
        };

        let result = classify_documents(&input, FailurePolicy::default()).unwrap();

        assert_eq!(result.documents.len(), 1);
        assert_eq!(result.documents[0].base.id, markdown_id);
        assert_eq!(result.documents[0].document_type, "text");
        assert!(result.failures.entries().is_empty());
        assert!(result.failures.unreached_items().is_empty());
    }

    /// Counts `retrieve` and `retrieve_prefix` calls over a [`MockStorage`].
    struct CountingStorage {
        inner: MockStorage,
        full_reads: std::sync::atomic::AtomicUsize,
        prefix_reads: std::sync::atomic::AtomicUsize,
    }

    #[async_trait::async_trait]
    impl StorageTrait for CountingStorage {
        async fn store(
            &self,
            data: &[u8],
            file_name: &str,
        ) -> Result<String, cognee_storage::StorageError> {
            self.inner.store(data, file_name).await
        }
        async fn store_stream_dyn(
            &self,
            reader: &mut (dyn tokio::io::AsyncRead + Unpin + Send),
            file_name: &str,
        ) -> Result<String, cognee_storage::StorageError> {
            self.inner.store_stream_dyn(reader, file_name).await
        }
        async fn create_writer(
            &self,
            file_name: &str,
        ) -> Result<cognee_storage::StorageWriter, cognee_storage::StorageError> {
            self.inner.create_writer(file_name).await
        }
        async fn retrieve(&self, location: &str) -> Result<Vec<u8>, cognee_storage::StorageError> {
            self.full_reads
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.inner.retrieve(location).await
        }
        async fn retrieve_prefix(
            &self,
            location: &str,
            max_len: usize,
        ) -> Result<Vec<u8>, cognee_storage::StorageError> {
            self.prefix_reads
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let mut bytes = self.inner.retrieve(location).await?;
            bytes.truncate(max_len);
            Ok(bytes)
        }
        async fn exists(&self, location: &str) -> Result<bool, cognee_storage::StorageError> {
            self.inner.exists(location).await
        }
        async fn delete(&self, location: &str) -> Result<(), cognee_storage::StorageError> {
            self.inner.delete(location).await
        }
        fn get_full_path(&self, location: &str) -> std::path::PathBuf {
            self.inner.get_full_path(location)
        }
        fn base_path(&self) -> &str {
            self.inner.base_path()
        }
        async fn initialize(&self) -> Result<(), cognee_storage::StorageError> {
            self.inner.initialize().await
        }
        async fn remove_all(&self) -> Result<(), cognee_storage::StorageError> {
            self.inner.remove_all().await
        }
    }

    /// A text document of unknown type is probed before it is read: a bad
    /// prefix fails it without the full `retrieve`, and a good one goes on to
    /// the full read, which the loader decodes strictly.
    #[tokio::test]
    async fn an_unknown_type_document_is_probed_before_the_full_read() {
        let storage = CountingStorage {
            inner: MockStorage::new(),
            full_reads: Default::default(),
            prefix_reads: Default::default(),
        };
        let bad = storage.store(&[0xFF, 0x00, 0x13], "bad.zip").await.unwrap();
        let good = storage
            .store(b"Alice works at Acme.", "good.xyz")
            .await
            .unwrap();
        let document = |location: String, extension: &str| {
            let data = Data::builder(
                Uuid::new_v4(),
                format!("doc.{extension}"),
                location,
                format!("file://doc.{extension}"),
                extension,
                "application/octet-stream",
                format!("hash-{extension}"),
                Uuid::new_v4(),
            )
            .build();
            cognee_models::classify_documents(std::slice::from_ref(&data))
                .pop()
                .unwrap()
        };
        let run = |document: Document| {
            let input = ClassifiedDocuments {
                failures: FailureReport::default(),
                documents: vec![document],
                dataset_id: Uuid::new_v4(),
                user_id: None,
                tenant_id: None,
            };
            let storage = &storage;
            async move {
                extract_chunks_from_documents(
                    &input,
                    storage,
                    100,
                    TokenCounterKind::Word,
                    TokenCountMode::Span,
                    None,
                    &LoaderRegistry::default(),
                    CognifyConfig::default()
                        .with_rollback_scope(crate::RollbackScope::FailedItems)
                        .failure_policy(),
                    None,
                )
                .await
            }
        };
        let full = || storage.full_reads.load(std::sync::atomic::Ordering::SeqCst);
        let prefix = || {
            storage
                .prefix_reads
                .load(std::sync::atomic::Ordering::SeqCst)
        };

        let outcome = run(document(bad, "zip")).await;
        assert!(
            match &outcome {
                Ok(extracted) => !extracted.failures.failed_items().is_empty(),
                Err(_) => true,
            },
            "the bad file fails: {outcome:?}"
        );
        assert_eq!((prefix(), full()), (1, 0), "failed on the probe alone");

        let extracted = run(document(good, "xyz")).await.unwrap();
        assert!(!extracted.chunks.is_empty());
        assert_eq!((prefix(), full()), (2, 1), "probed, then read whole");
    }

    /// The UTF-8 probe accepts a prefix that a cut ended inside a valid
    /// multi-byte sequence, and rejects bytes that are invalid outright.
    #[test]
    fn the_utf8_probe_allows_a_cut_sequence_and_rejects_bad_bytes() {
        assert!(utf8_prefix_check("héllo".as_bytes()).is_ok());
        // "é" is 0xC3 0xA9; a cut after 0xC3 is not an error.
        assert!(utf8_prefix_check(&[b'h', 0xC3]).is_ok());
        let err = utf8_prefix_check(&[b'h', 0xFF, b'i']).unwrap_err();
        assert!(err.to_string().contains("Invalid UTF-8"), "{err}");
    }

    /// An extension the table does not list is read as text, as Python's
    /// `document_class_for` does (`classify_documents.py:131`, SDK-1694 O10):
    /// a document, not a skipped or unreached item.
    #[test]
    fn an_unlisted_extension_is_classified_as_text() {
        let items: Vec<Data> = [
            ("main.py", "py", "text/x-python"),
            ("data.xyz", "xyz", "application/octet-stream"),
        ]
        .into_iter()
        .map(|(name, ext, mime)| {
            Data::builder(
                Uuid::new_v4(),
                name,
                format!("/storage/{name}"),
                format!("file://{name}"),
                ext,
                mime,
                format!("hash-{ext}"),
                Uuid::new_v4(),
            )
            .build()
        })
        .collect();
        let ids: Vec<Uuid> = items.iter().map(|d| d.id).collect();

        let input = CognifyInput {
            data_items: items,
            dataset_id: Uuid::new_v4(),
            user_id: None,
            tenant_id: None,
        };

        let result = classify_documents(&input, FailurePolicy::default()).unwrap();

        assert_eq!(
            result
                .documents
                .iter()
                .map(|d| d.data_id)
                .collect::<Vec<_>>(),
            ids
        );
        for document in &result.documents {
            assert_eq!(document.document_type, "text", "{}", document.extension);
            assert_eq!(document.base.data_type, "TextDocument");
        }
        assert!(result.failures.entries().is_empty());
        assert!(result.failures.unreached_items().is_empty());
    }

    #[tokio::test]
    async fn test_extract_chunks_from_documents() {
        let storage = Arc::new(MockStorage::new());
        let location = storage
            .store(b"Hello world. This is a test.", "test.txt")
            .await
            .unwrap();

        let doc_id = Uuid::new_v4();
        let mut base = DataPoint::new("TextDocument", None);
        base.id = doc_id;
        base.importance_weight = Some(0.9);
        base.source_content_hash = Some("data-hash".to_string());
        base.set_metadata("index_fields", serde_json::json!(["name"]));
        let doc = Document {
            base,
            document_type: "text".to_string(),
            name: "test.txt".to_string(),
            raw_data_location: location,
            mime_type: "text/plain".to_string(),
            extension: "txt".to_string(),
            data_id: doc_id,
            external_metadata: None,
        };

        let input = ClassifiedDocuments {
            failures: FailureReport::default(),
            documents: vec![doc],
            dataset_id: Uuid::new_v4(),
            user_id: None,
            tenant_id: None,
        };

        let registry = LoaderRegistry::default();
        let result = extract_chunks_from_documents(
            &input,
            &*storage,
            100,
            TokenCounterKind::Word,
            TokenCountMode::Span,
            None,
            &registry,
            CognifyConfig::default().failure_policy(),
            None,
        )
        .await
        .unwrap();
        assert!(!result.chunks.is_empty());
        // importance_weight propagates from Document to every chunk (regular path).
        assert!(
            result
                .chunks
                .iter()
                .all(|c| c.base.importance_weight == Some(0.9)),
            "every chunk must inherit the document's importance_weight"
        );
        // So does the data item's content hash (Python's provenance stamp,
        // SDK-1828 N1).
        assert!(
            result
                .chunks
                .iter()
                .all(|c| c.base.source_content_hash.as_deref() == Some("data-hash")),
            "every chunk must inherit the document's source_content_hash"
        );
    }

    /// A summary carries its chunk's `source_content_hash`, as Python's
    /// provenance stamp copies it from the chunk the summary task read
    /// (SDK-1828 N1).
    #[tokio::test]
    async fn summarize_text_copies_the_chunk_content_hash() {
        use cognee_test_utils::MockLlm;

        let mut chunk = DocumentChunk::new(
            Uuid::new_v4(),
            "Alice works at Acme in Berlin.".to_string(),
            6,
            0,
            "paragraph_end".to_string(),
            Uuid::new_v4(),
        );
        chunk.base.source_content_hash = Some("data-hash".to_string());
        let input = ExtractedChunks {
            chunks: vec![chunk],
            documents: vec![],
            dataset_id: Uuid::new_v4(),
            user_id: None,
            tenant_id: None,
            failures: FailureReport::default(),
        };
        let llm: Arc<dyn Llm> = Arc::new(MockLlm::empty().with_summary_response(
            serde_json::json!({"summary": "Alice at Acme.", "description": "Short."}).to_string(),
        ));
        let result = summarize_text(&input, llm, &CognifyConfig::default())
            .await
            .unwrap();
        assert_eq!(result.summaries.len(), 1);
        assert_eq!(
            result.summaries[0].base.source_content_hash.as_deref(),
            Some("data-hash")
        );
    }

    // -- Chunker selection (SDK-1042) ---------------------------------------

    use crate::config::ChunkStrategy;

    /// Store `content` as a document of `document_type` and chunk it through
    /// [`extract_chunks_from_documents`] with `config`'s chunker.
    async fn chunk_with(
        content: &str,
        document_type: &str,
        registry: &LoaderRegistry,
        max_chunk_size: usize,
        config: &CognifyConfig,
    ) -> Result<ExtractedChunks, CognifyError> {
        chunk_with_metadata(
            content,
            document_type,
            registry,
            max_chunk_size,
            config,
            None,
        )
        .await
    }

    async fn chunk_with_metadata(
        content: &str,
        document_type: &str,
        registry: &LoaderRegistry,
        max_chunk_size: usize,
        config: &CognifyConfig,
        external_metadata: Option<&str>,
    ) -> Result<ExtractedChunks, CognifyError> {
        let storage = Arc::new(MockStorage::new());
        let location = storage.store(content.as_bytes(), "doc.txt").await.unwrap();
        let doc_id = Uuid::new_v4();
        let mut base = DataPoint::new("TextDocument", None);
        base.id = doc_id;
        base.importance_weight = Some(0.5);
        let input = ClassifiedDocuments {
            failures: FailureReport::default(),
            documents: vec![Document {
                base,
                document_type: document_type.to_string(),
                name: "doc.txt".to_string(),
                raw_data_location: location,
                mime_type: "text/plain".to_string(),
                extension: "txt".to_string(),
                data_id: doc_id,
                external_metadata: external_metadata.map(str::to_owned),
            }],
            dataset_id: Uuid::new_v4(),
            user_id: None,
            tenant_id: None,
        };
        let chunker = resolve_chunker(config);
        extract_chunks_from_documents(
            &input,
            &*storage,
            max_chunk_size,
            TokenCounterKind::Word,
            TokenCountMode::Span,
            None,
            registry,
            config.failure_policy(),
            chunker.as_deref(),
        )
        .await
    }

    /// A loader handing its lines to the chunk stage as `LoaderOutput::Rows`,
    /// the shape the (feature-gated) CSV loader produces.
    struct RowsLoader;

    #[async_trait::async_trait]
    impl cognee_ingestion::loaders::DocumentLoader for RowsLoader {
        async fn extract(
            &self,
            bytes: &[u8],
            _doc: &Document,
        ) -> Result<LoaderOutput, cognee_ingestion::loaders::LoaderError> {
            Ok(LoaderOutput::Rows(
                String::from_utf8_lossy(bytes)
                    .lines()
                    .map(str::to_owned)
                    .collect(),
            ))
        }

        fn engine_name(&self) -> &'static str {
            "rows_test_loader"
        }
    }

    fn rows_registry() -> LoaderRegistry {
        let mut registry = LoaderRegistry::default();
        registry.register("rows", Arc::new(RowsLoader));
        registry
    }

    fn chunk_ids(chunks: &[DocumentChunk]) -> Vec<Option<&str>> {
        chunks.iter().map(|c| c.chunker_id.as_deref()).collect()
    }

    fn texts(chunks: &[DocumentChunk]) -> Vec<&str> {
        chunks.iter().map(|c| c.text.as_str()).collect()
    }

    #[tokio::test]
    async fn default_text_chunks_carry_the_text_chunker_id() {
        let result = chunk_with(
            "Hello world. This is a test.",
            "text",
            &LoaderRegistry::default(),
            100,
            &CognifyConfig::default(),
        )
        .await
        .unwrap();
        assert!(!result.chunks.is_empty());
        assert!(
            chunk_ids(&result.chunks)
                .iter()
                .all(|id| *id == Some(cognee_chunking::TEXT_CHUNKER_ID))
        );
    }

    /// Every chunk carries Python's `document_name` and its document's
    /// normalized `external_metadata`; only the paragraph chunker (Python's
    /// `TextChunker`) adds `content_hash` and `max_chunk_tokens`.
    #[tokio::test]
    async fn chunks_carry_pythons_document_fields() {
        let metadata =
            "{\n    \"source\": \"manual\",\n    \"tags\": [\n        \"\\u00e9\"\n    ]\n}";
        let text = chunk_with_metadata(
            "Hello world. This is a test.",
            "text",
            &LoaderRegistry::default(),
            100,
            &CognifyConfig::default(),
            Some(metadata),
        )
        .await
        .unwrap();
        assert!(!text.chunks.is_empty());
        for chunk in &text.chunks {
            assert_eq!(chunk.document_name.as_deref(), Some("doc.txt"));
            // Python: `json.dumps(json.loads(document.external_metadata))`.
            assert_eq!(
                chunk.external_metadata.as_deref(),
                Some(r#"{"source": "manual", "tags": ["\u00e9"]}"#)
            );
            assert_eq!(
                chunk.content_hash.as_deref(),
                Some(cognee_chunking::chunk_content_hash(&chunk.text).as_str())
            );
            assert_eq!(chunk.max_chunk_tokens, Some(100));
        }

        let rows = chunk_with(
            "a: 1\nb: 2",
            "rows",
            &rows_registry(),
            100,
            &CognifyConfig::default(),
        )
        .await
        .unwrap();
        assert!(!rows.chunks.is_empty());
        for chunk in &rows.chunks {
            assert_eq!(chunk.document_name.as_deref(), Some("doc.txt"));
            // No metadata on the document: none on the chunk.
            assert_eq!(chunk.external_metadata, None);
            // Python's `CsvChunker` sets neither.
            assert_eq!(chunk.content_hash, None);
            assert_eq!(chunk.max_chunk_tokens, None);
        }
    }

    /// The validation row for extraction-22: `chunk_strategy = Recursive`
    /// yields different boundaries than the default paragraph chunker.
    #[tokio::test]
    async fn the_recursive_strategy_changes_chunk_boundaries() {
        let text = (0..80)
            .map(|i| format!("Sentence number {i} is right here."))
            .collect::<Vec<_>>()
            .join(" ");
        let registry = LoaderRegistry::default();
        let paragraph = chunk_with(&text, "text", &registry, 60, &CognifyConfig::default())
            .await
            .unwrap();
        let recursive = chunk_with(
            &text,
            "text",
            &registry,
            2000,
            &CognifyConfig::default().with_chunk_strategy(ChunkStrategy::Recursive),
        )
        .await
        .unwrap();
        assert_ne!(texts(&paragraph.chunks), texts(&recursive.chunks));
        assert!(
            chunk_ids(&recursive.chunks)
                .iter()
                .all(|id| *id == Some(cognee_chunking::LANGCHAIN_CHUNKER_ID))
        );
        // Chunk bookkeeping still runs for a non-default chunker.
        assert!(
            recursive
                .chunks
                .iter()
                .all(|c| c.base.importance_weight == Some(0.5))
        );
    }

    /// Python raises when a LangchainChunker split is over the token budget;
    /// that fails the file, not the whole batch.
    #[tokio::test]
    async fn an_oversized_recursive_split_fails_the_document() {
        let config = CognifyConfig::default()
            .with_chunk_strategy(ChunkStrategy::Recursive)
            .with_failure_stop(FailureStop::RunToEnd);
        let result = chunk_with(
            &"word ".repeat(300),
            "text",
            &LoaderRegistry::default(),
            50,
            &config,
        )
        .await
        .unwrap();
        assert!(result.chunks.is_empty());
        let entries = result.failures.entries();
        assert_eq!(entries.len(), 1);
        assert!(
            entries[0].error.contains("larger than the maximum"),
            "{}",
            entries[0].error
        );
    }

    #[tokio::test]
    async fn loader_rows_default_to_the_csv_chunker() {
        let result = chunk_with(
            "name: Alice, age: 30\nname: Bob, age: 25",
            "rows",
            &rows_registry(),
            100,
            &CognifyConfig::default(),
        )
        .await
        .unwrap();
        assert_eq!(
            texts(&result.chunks),
            vec!["name: Alice, age: 30", "name: Bob, age: 25"]
        );
        assert!(
            chunk_ids(&result.chunks)
                .iter()
                .all(|id| *id == Some(cognee_chunking::CSV_CHUNKER_ID))
        );
    }

    /// A selected chunker applies to loader rows too (Python's `CsvDocument`
    /// hands its text to whichever chunker was chosen).
    #[tokio::test]
    async fn a_selected_chunker_applies_to_loader_rows() {
        let result = chunk_with(
            "name: Alice, age: 30\nname: Bob, age: 25",
            "rows",
            &rows_registry(),
            100,
            &CognifyConfig::default().with_chunk_strategy(ChunkStrategy::Recursive),
        )
        .await
        .unwrap();
        assert_eq!(result.chunks.len(), 1, "{:?}", texts(&result.chunks));
        assert_eq!(
            result.chunks[0].chunker_id.as_deref(),
            Some(cognee_chunking::LANGCHAIN_CHUNKER_ID)
        );
    }

    /// `--chunker CsvChunker` on plain text cuts rows, as Python's CsvChunker
    /// does on whatever text its document yields.
    #[tokio::test]
    async fn the_csv_strategy_row_chunks_text_documents() {
        let result = chunk_with(
            "a: 1, b: 2\n\nc: 3, d: 4",
            "text",
            &LoaderRegistry::default(),
            100,
            &CognifyConfig::default().with_chunk_strategy(ChunkStrategy::Csv),
        )
        .await
        .unwrap();
        assert_eq!(texts(&result.chunks), vec!["a: 1, b: 2", "c: 3, d: 4"]);
        assert!(result.chunks.iter().all(|c| c.cut_type == "row_end"));
    }

    #[tokio::test]
    async fn the_json_list_strategy_gives_one_chunk_per_item() {
        let result = chunk_with(
            r#"["first", "second item", {"k": "v"}]"#,
            "text",
            &LoaderRegistry::default(),
            100,
            &CognifyConfig::default().with_chunk_strategy(ChunkStrategy::JsonList),
        )
        .await
        .unwrap();
        assert_eq!(
            texts(&result.chunks),
            vec!["first", "second item", "{'k': 'v'}"]
        );
        assert!(
            chunk_ids(&result.chunks)
                .iter()
                .all(|id| *id == Some(cognee_chunking::JSON_LIST_CHUNKER_ID))
        );
    }

    /// End-to-end through the chunk stage for the overlap chunker
    /// (storage-chunking-10's integration row).
    #[tokio::test]
    async fn the_overlap_strategy_repeats_content_across_chunks() {
        let text = (0..40)
            .map(|i| format!("W{i}a W{i}b."))
            .collect::<Vec<_>>()
            .join(" ");
        let result = chunk_with(
            &text,
            "text",
            &LoaderRegistry::default(),
            20,
            &CognifyConfig::default()
                .with_chunk_strategy(ChunkStrategy::Overlap)
                .with_chunk_overlap_ratio(0.5),
        )
        .await
        .unwrap();
        assert!(result.chunks.len() > 2);
        for pair in result.chunks.windows(2) {
            let last = pair[0].text.split_whitespace().last().unwrap();
            assert!(
                pair[1].text.split_whitespace().any(|w| w == last),
                "no overlap: {:?} / {:?}",
                pair[0].text,
                pair[1].text
            );
        }
        assert!(
            chunk_ids(&result.chunks)
                .iter()
                .all(|id| *id == Some(cognee_chunking::TEXT_CHUNKER_OVERLAP_ID))
        );
    }

    /// storage-chunking-09: a custom chunker's output is stamped with its id.
    #[tokio::test]
    async fn custom_chunker_output_is_stamped_with_its_id() {
        let closure = CognifyConfig::default().with_custom_chunker(Arc::new(|t: &str, _| {
            t.split(';').map(str::to_owned).collect()
        }));
        let result = chunk_with("a;b;c", "text", &LoaderRegistry::default(), 100, &closure)
            .await
            .unwrap();
        assert_eq!(texts(&result.chunks), vec!["a", "b", "c"]);
        assert!(
            chunk_ids(&result.chunks)
                .iter()
                .all(|id| *id == Some(cognee_chunking::CUSTOM_CHUNKER_ID))
        );

        let named =
            CognifyConfig::default().with_chunker(Arc::new(cognee_chunking::FnChunker::with_id(
                "my_chunker_v2",
                Arc::new(|t: &str, _| vec![t.to_owned()]),
            )));
        let result = chunk_with("whole", "text", &LoaderRegistry::default(), 100, &named)
            .await
            .unwrap();
        assert_eq!(
            result.chunks[0].chunker_id.as_deref(),
            Some("my_chunker_v2")
        );
    }

    /// An unvalidated invalid chunker config fails each document; it never
    /// falls back to the default chunker.
    #[tokio::test]
    async fn an_invalid_chunker_config_fails_documents_instead_of_falling_back() {
        let config = CognifyConfig::default()
            .with_chunk_strategy(ChunkStrategy::Overlap)
            .with_chunk_overlap_ratio(1.5)
            .with_failure_stop(FailureStop::RunToEnd);
        let result = chunk_with(
            "Hello world.",
            "text",
            &LoaderRegistry::default(),
            100,
            &config,
        )
        .await
        .unwrap();
        assert!(result.chunks.is_empty());
        assert!(
            result.failures.entries()[0]
                .error
                .contains("overlap ratio must be in [0, 1)")
        );
    }

    /// Drives the cognify-level provenance wrapper (`upsert_provenance`) and its
    /// wiring, not just the DB seam (`upsert_provenance_graph`): one document
    /// must produce exactly one provenance node written through the wrapper, so
    /// a regression in the wrapper's own wiring (a dropped call) is caught
    /// deterministically without an LLM.
    #[tokio::test]
    async fn upsert_provenance_writes_document_node_through_wrapper() {
        use cognee_database::ops::datasets::create_dataset;
        use cognee_database::ops::graph_storage::get_nodes_by_dataset;
        use cognee_database::{connect, initialize};
        use cognee_models::Dataset;

        let db = connect("sqlite::memory:").await.expect("connect");
        initialize(&db).await.expect("migrate");

        let user_id = Uuid::new_v4();
        let dataset_id = Uuid::new_v4();
        create_dataset(
            &db,
            Dataset::new("prov-wrapper".into(), user_id, None, dataset_id),
        )
        .await
        .expect("seed dataset");

        let doc_id = Uuid::new_v4();
        let mut base = DataPoint::new("TextDocument", None);
        base.id = doc_id;
        base.set_metadata("index_fields", serde_json::json!(["name"]));
        let doc = Document {
            base,
            document_type: "text".to_string(),
            name: "prov.txt".to_string(),
            raw_data_location: "text://prov".to_string(),
            mime_type: "text/plain".to_string(),
            extension: "txt".to_string(),
            data_id: doc_id,
            external_metadata: None,
        };

        upsert_provenance(
            &db,
            LedgerIdentity::new(None, Some(user_id), dataset_id, None),
            &[],    // chunks
            &[],    // entities
            &[],    // edges
            &[],    // summaries
            &[doc], // documents
            &[],    // structural_edges
            &ArtifactProducers::default(),
        )
        .await
        .expect("wrapper provenance upsert must succeed");

        let nodes = get_nodes_by_dataset(&db, dataset_id).await.expect("query");
        assert_eq!(
            nodes.len(),
            1,
            "the document's provenance node must be written through the wrapper",
        );
        assert_eq!(
            nodes[0].slug, doc_id,
            "provenance node slug is the document id",
        );
    }

    /// A merged entity must appear in the `contains` list of *every* chunk that
    /// produced it, not just the first-seen one.
    ///
    /// `extract_graph_from_data` needs a live fact extractor, so the map
    /// construction is tested through its own helper. The two-producer
    /// assertion is what fails against the previous single-`metadata["chunk_id"]`
    /// keying: the second chunk got no `contains` link, leaving the shared
    /// entity at degree one for `sweep_orphan_nodes` to reap.
    #[test]
    fn chunk_entity_links_lists_a_merged_entity_under_every_producer() {
        let dataset_id = Uuid::new_v4();
        let (chunk_a, chunk_b) = (Uuid::new_v4(), Uuid::new_v4());

        let entity_type = EntityType::from_node_type("Person", Some(dataset_id));
        let mut entity = Entity::from_node("alice_1", "Alice", "", entity_type.base.id, None);
        // Merging stamps only the first-seen chunk, which is exactly what the
        // old keying read — so chunk_b is the assertion that regresses.
        entity
            .base
            .set_metadata("chunk_id", json!(chunk_a.to_string()));
        let entity_id = entity.base.id;
        let nodes = vec![GraphNodePair::new(entity, Some(entity_type))];

        let mut producers = ArtifactProducers::default();
        producers.record_entity(entity_id, chunk_a);
        producers.record_entity(entity_id, chunk_b);

        let links = chunk_entity_links(&nodes, &[], &producers);

        let expected = vec![json!(entity_id.to_string())];
        assert_eq!(
            links.get(&chunk_a),
            Some(&expected),
            "the first-seen chunk keeps its link"
        );
        assert_eq!(
            links.get(&chunk_b),
            Some(&expected),
            "the second producing chunk must link the merged entity too"
        );
    }

    /// Entities with no producer set — ontology-derived nodes, and callers that
    /// build their own node list — keep the old `metadata["chunk_id"]` keying.
    #[test]
    fn chunk_entity_links_falls_back_to_the_chunk_id_stamp() {
        let dataset_id = Uuid::new_v4();
        let chunk_id = Uuid::new_v4();

        let entity_type = EntityType::from_node_type("Person", Some(dataset_id));
        let mut entity = Entity::from_node("bob_1", "Bob", "", entity_type.base.id, None);
        entity
            .base
            .set_metadata("chunk_id", json!(chunk_id.to_string()));
        let entity_id = entity.base.id;
        let nodes = vec![GraphNodePair::new(entity, Some(entity_type))];

        let links = chunk_entity_links(&nodes, &[], &ArtifactProducers::default());

        assert_eq!(links.len(), 1);
        assert_eq!(
            links.get(&chunk_id),
            Some(&vec![json!(entity_id.to_string())])
        );
    }

    /// Seed a dataset and return the in-memory connection plus its ids.
    async fn provenance_fixture() -> (cognee_database::DatabaseConnection, Uuid, Uuid) {
        use cognee_database::ops::datasets::create_dataset;
        use cognee_database::{connect, initialize};
        use cognee_models::Dataset;

        let db = connect("sqlite::memory:").await.expect("connect");
        initialize(&db).await.expect("migrate");

        let user_id = Uuid::new_v4();
        let dataset_id = Uuid::new_v4();
        create_dataset(
            &db,
            Dataset::new("prov-producers".into(), user_id, None, dataset_id),
        )
        .await
        .expect("seed dataset");

        (db, user_id, dataset_id)
    }

    fn provenance_chunk(chunk_id: Uuid, document_id: Uuid) -> DocumentChunk {
        DocumentChunk::new(
            chunk_id,
            "chunk text".to_string(),
            2,
            0,
            "sentence_end".to_string(),
            document_id,
        )
    }

    /// A merged entity claimed by two files must own one row per file: the
    /// exclusivity check spares a slug only when another `data_id` in the
    /// dataset claims it, so a single row lets deleting one file sweep an
    /// entity the other still references.
    #[tokio::test]
    async fn upsert_provenance_writes_one_entity_row_per_producing_data_item() {
        use cognee_database::ops::graph_storage::get_nodes_by_dataset;

        let (db, user_id, dataset_id) = provenance_fixture().await;

        let (doc_a, doc_b) = (Uuid::new_v4(), Uuid::new_v4());
        let (chunk_a, chunk_b) = (Uuid::new_v4(), Uuid::new_v4());
        let chunks = vec![
            provenance_chunk(chunk_a, doc_a),
            provenance_chunk(chunk_b, doc_b),
        ];

        let entity_type = EntityType::from_node_type("Person", Some(dataset_id));
        let entity = Entity::from_node("alice_1", "Alice", "", entity_type.base.id, None);
        let entity_id = entity.base.id;
        let entities = vec![GraphNodePair::new(entity, Some(entity_type))];

        let mut producers = ArtifactProducers::default();
        producers.record_entity(entity_id, chunk_a);
        producers.record_entity(entity_id, chunk_b);

        upsert_provenance(
            &db,
            LedgerIdentity::new(None, Some(user_id), dataset_id, None),
            &chunks,
            &entities,
            &[],
            &[],
            &[],
            &[],
            &producers,
        )
        .await
        .expect("provenance upsert must succeed");

        let rows: Vec<_> = get_nodes_by_dataset(&db, dataset_id)
            .await
            .expect("query")
            .into_iter()
            .filter(|n| n.slug == entity_id)
            .collect();

        assert_eq!(rows.len(), 2, "one ownership row per producing data item");

        let mut owners: Vec<Uuid> = rows.iter().map(|n| n.data_id).collect();
        owners.sort();
        let mut expected = vec![doc_a, doc_b];
        expected.sort();
        assert_eq!(owners, expected);

        for row in &rows {
            assert_eq!(
                row.id,
                provenance_node_id(None, user_id, dataset_id, row.data_id, entity_id),
                "the row id keeps the shared-DB scheme, which already carries data_id",
            );
        }
    }

    /// Two chunks of the *same* file are two producers but one data item.
    /// Without deduplication `provenance_node_id` would mint the same primary
    /// key twice in one batch.
    #[tokio::test]
    async fn upsert_provenance_collapses_two_chunks_of_one_file_to_one_row() {
        use cognee_database::ops::graph_storage::get_nodes_by_dataset;

        let (db, user_id, dataset_id) = provenance_fixture().await;

        let doc_a = Uuid::new_v4();
        let (chunk_1, chunk_2) = (Uuid::new_v4(), Uuid::new_v4());
        let chunks = vec![
            provenance_chunk(chunk_1, doc_a),
            provenance_chunk(chunk_2, doc_a),
        ];

        let entity_type = EntityType::from_node_type("Person", Some(dataset_id));
        let entity = Entity::from_node("alice_1", "Alice", "", entity_type.base.id, None);
        let entity_id = entity.base.id;
        let entities = vec![GraphNodePair::new(entity, Some(entity_type))];

        let mut producers = ArtifactProducers::default();
        producers.record_entity(entity_id, chunk_1);
        producers.record_entity(entity_id, chunk_2);

        upsert_provenance(
            &db,
            LedgerIdentity::new(None, Some(user_id), dataset_id, None),
            &chunks,
            &entities,
            &[],
            &[],
            &[],
            &[],
            &producers,
        )
        .await
        .expect("provenance upsert must succeed");

        let rows: Vec<_> = get_nodes_by_dataset(&db, dataset_id)
            .await
            .expect("query")
            .into_iter()
            .filter(|n| n.slug == entity_id)
            .collect();

        assert_eq!(rows.len(), 1, "one data item owns the entity once");
        assert_eq!(rows[0].data_id, doc_a);
    }

    /// Callers that build a `SummarizedData` themselves hand over no producer
    /// set; those entities keep the old single-`chunk_id` attribution.
    #[tokio::test]
    async fn upsert_provenance_falls_back_to_chunk_metadata_without_producers() {
        use cognee_database::ops::graph_storage::get_nodes_by_dataset;

        let (db, user_id, dataset_id) = provenance_fixture().await;

        let doc_a = Uuid::new_v4();
        let chunk_a = Uuid::new_v4();
        let chunks = vec![provenance_chunk(chunk_a, doc_a)];

        let entity_type = EntityType::from_node_type("Person", Some(dataset_id));
        let mut entity = Entity::from_node("alice_1", "Alice", "", entity_type.base.id, None);
        entity
            .base
            .set_metadata("chunk_id", json!(chunk_a.to_string()));
        let entity_id = entity.base.id;
        let entities = vec![GraphNodePair::new(entity, Some(entity_type))];

        upsert_provenance(
            &db,
            LedgerIdentity::new(None, Some(user_id), dataset_id, None),
            &chunks,
            &entities,
            &[],
            &[],
            &[],
            &[],
            &ArtifactProducers::default(),
        )
        .await
        .expect("provenance upsert must succeed");

        let rows: Vec<_> = get_nodes_by_dataset(&db, dataset_id)
            .await
            .expect("query")
            .into_iter()
            .filter(|n| n.slug == entity_id)
            .collect();

        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].data_id, doc_a);
    }

    /// An edge produced by two files must own one row per file: the rows share
    /// a `slug`, and `get_unique_edges_for_data` spares a slug only when
    /// another owner's row claims it — so a single row lets
    /// deleting one file sweep an edge (and its EdgeType/Triplet vectors) the
    /// other still references.
    ///
    /// Before per-producer rows existed the edge resolved to a nil `data_id`,
    /// which the exclusivity query never selects at all, so its vectors
    /// outlived every file that produced them.
    #[tokio::test]
    async fn upsert_provenance_writes_one_edge_row_per_producing_data_item() {
        use cognee_database::ops::graph_storage::get_edges_by_dataset;

        let (db, user_id, dataset_id) = provenance_fixture().await;

        let (doc_a, doc_b) = (Uuid::new_v4(), Uuid::new_v4());
        let (chunk_a, chunk_b) = (Uuid::new_v4(), Uuid::new_v4());
        let chunks = vec![
            provenance_chunk(chunk_a, doc_a),
            provenance_chunk(chunk_b, doc_b),
        ];

        // Two entities, each stamped with a *different* file's chunk, so the
        // no-producer fallback would have yielded nil.
        let entity_type = EntityType::from_node_type("Person", Some(dataset_id));
        let mut alice = Entity::from_node("alice_1", "Alice", "", entity_type.base.id, None);
        alice
            .base
            .set_metadata("chunk_id", json!(chunk_a.to_string()));
        let mut bob = Entity::from_node("bob_1", "Bob", "", entity_type.base.id, None);
        bob.base
            .set_metadata("chunk_id", json!(chunk_b.to_string()));
        let (alice_id, bob_id) = (alice.base.id, bob.base.id);
        let entities = vec![
            GraphNodePair::new(alice, Some(entity_type.clone())),
            GraphNodePair::new(bob, Some(entity_type)),
        ];

        let mut edge = GraphEdgePair::new(alice_id, bob_id, "knows");
        edge.add_property("edge_text", "Alice knows Bob");
        let mut producers = ArtifactProducers::default();
        producers.record_edge(edge.dedup_key(), chunk_a);
        producers.record_edge(edge.dedup_key(), chunk_b);

        upsert_provenance(
            &db,
            LedgerIdentity::new(None, Some(user_id), dataset_id, None),
            &chunks,
            &entities,
            std::slice::from_ref(&edge),
            &[],
            &[],
            &[],
            &producers,
        )
        .await
        .expect("provenance upsert must succeed");

        let rows: Vec<_> = get_edges_by_dataset(&db, dataset_id)
            .await
            .expect("query")
            .into_iter()
            .filter(|e| e.source_node_id == alice_id && e.destination_node_id == bob_id)
            .collect();

        assert_eq!(rows.len(), 2, "one ownership row per producing data item");

        let mut owners: Vec<Uuid> = rows.iter().map(|e| e.data_id).collect();
        owners.sort();
        let mut expected = vec![doc_a, doc_b];
        expected.sort();
        assert_eq!(owners, expected);

        for row in &rows {
            assert_eq!(
                row.id,
                provenance_edge_id(
                    None,
                    user_id,
                    dataset_id,
                    row.data_id,
                    alice_id,
                    "knows",
                    bob_id
                ),
                "the row id folds in data_id, which is what lets the rows coexist",
            );
        }
        assert_ne!(rows[0].id, rows[1].id, "the two rows must not collide");

        // The load-bearing assertion: the exclusivity query compares `slug`,
        // so both rows must claim the *same* edge.
        assert_eq!(
            rows[0].slug,
            triplet_slug(alice_id, "knows", bob_id),
            "the slug identifies the edge itself, independent of its owner"
        );
        assert_eq!(rows[0].slug, rows[1].slug);
    }

    /// Two chunks of the *same* file are two producers but one data item — the
    /// edge twin of the entity case above. Without deduplication
    /// `provenance_edge_id` would mint the same primary key twice in one batch.
    #[tokio::test]
    async fn upsert_provenance_collapses_two_chunks_of_one_file_to_one_edge_row() {
        use cognee_database::ops::graph_storage::get_edges_by_dataset;

        let (db, user_id, dataset_id) = provenance_fixture().await;

        let doc_a = Uuid::new_v4();
        let (chunk_1, chunk_2) = (Uuid::new_v4(), Uuid::new_v4());
        let chunks = vec![
            provenance_chunk(chunk_1, doc_a),
            provenance_chunk(chunk_2, doc_a),
        ];

        let entity_type = EntityType::from_node_type("Person", Some(dataset_id));
        let alice = Entity::from_node("alice_1", "Alice", "", entity_type.base.id, None);
        let bob = Entity::from_node("bob_1", "Bob", "", entity_type.base.id, None);
        let (alice_id, bob_id) = (alice.base.id, bob.base.id);
        let entities = vec![
            GraphNodePair::new(alice, Some(entity_type.clone())),
            GraphNodePair::new(bob, Some(entity_type)),
        ];

        let edge = GraphEdgePair::new(alice_id, bob_id, "knows");
        let mut producers = ArtifactProducers::default();
        producers.record_edge(edge.dedup_key(), chunk_1);
        producers.record_edge(edge.dedup_key(), chunk_2);

        upsert_provenance(
            &db,
            LedgerIdentity::new(None, Some(user_id), dataset_id, None),
            &chunks,
            &entities,
            std::slice::from_ref(&edge),
            &[],
            &[],
            &[],
            &producers,
        )
        .await
        .expect("provenance upsert must succeed");

        let rows: Vec<_> = get_edges_by_dataset(&db, dataset_id)
            .await
            .expect("query")
            .into_iter()
            .filter(|e| e.source_node_id == alice_id && e.destination_node_id == bob_id)
            .collect();

        assert_eq!(rows.len(), 1, "one data item owns the edge once");
        assert_eq!(rows[0].data_id, doc_a);
    }

    /// Callers that build a `SummarizedData` themselves hand over no producer
    /// set; those edges keep the old both-endpoints-agree attribution.
    #[tokio::test]
    async fn upsert_provenance_falls_back_to_endpoint_agreement_without_edge_producers() {
        use cognee_database::ops::graph_storage::get_edges_by_dataset;

        /// Stamp both endpoints with the given chunks and upsert one edge with
        /// an empty producer set, returning the rows written for it.
        async fn rows_for(
            source_chunk: Uuid,
            target_chunk: Uuid,
            chunk_docs: &[(Uuid, Uuid)],
        ) -> Vec<cognee_database::GraphEdge> {
            let (db, user_id, dataset_id) = provenance_fixture().await;
            let chunks: Vec<DocumentChunk> = chunk_docs
                .iter()
                .map(|(chunk_id, doc_id)| provenance_chunk(*chunk_id, *doc_id))
                .collect();

            let entity_type = EntityType::from_node_type("Person", Some(dataset_id));
            let mut alice = Entity::from_node("alice_1", "Alice", "", entity_type.base.id, None);
            alice
                .base
                .set_metadata("chunk_id", json!(source_chunk.to_string()));
            let mut bob = Entity::from_node("bob_1", "Bob", "", entity_type.base.id, None);
            bob.base
                .set_metadata("chunk_id", json!(target_chunk.to_string()));
            let (alice_id, bob_id) = (alice.base.id, bob.base.id);
            let entities = vec![
                GraphNodePair::new(alice, Some(entity_type.clone())),
                GraphNodePair::new(bob, Some(entity_type)),
            ];

            let edge = GraphEdgePair::new(alice_id, bob_id, "knows");

            upsert_provenance(
                &db,
                LedgerIdentity::new(None, Some(user_id), dataset_id, None),
                &chunks,
                &entities,
                std::slice::from_ref(&edge),
                &[],
                &[],
                &[],
                &ArtifactProducers::default(),
            )
            .await
            .expect("provenance upsert must succeed");

            get_edges_by_dataset(&db, dataset_id)
                .await
                .expect("query")
                .into_iter()
                .filter(|e| e.source_node_id == alice_id && e.destination_node_id == bob_id)
                .collect()
        }

        // Both endpoints from one file: that file owns the single row.
        let doc_a = Uuid::new_v4();
        let (chunk_1, chunk_2) = (Uuid::new_v4(), Uuid::new_v4());
        let rows = rows_for(chunk_1, chunk_2, &[(chunk_1, doc_a), (chunk_2, doc_a)]).await;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].data_id, doc_a);

        // Endpoints from different files: nil, exactly as before.
        let doc_b = Uuid::new_v4();
        let rows = rows_for(chunk_1, chunk_2, &[(chunk_1, doc_a), (chunk_2, doc_b)]).await;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].data_id, Uuid::nil());
    }

    /// A structural edge no document is known to have produced (a hand-built
    /// input with no producers and no entity behind it) keeps a nil `data_id`
    /// row, the claim every structural edge had before SDK-1694 O6; the nil
    /// is folded into the row id like every other edge's.
    #[tokio::test]
    async fn structural_edge_rows_keep_a_nil_data_id() {
        use cognee_database::ops::graph_storage::get_edges_by_dataset;

        let (db, user_id, dataset_id) = provenance_fixture().await;

        let source_id = Uuid::new_v4();
        let target_id = Uuid::new_v4();
        let structural = vec![(
            source_id.to_string(),
            target_id.to_string(),
            "is_a".to_string(),
            HashMap::new(),
        )];

        upsert_provenance(
            &db,
            LedgerIdentity::new(None, Some(user_id), dataset_id, None),
            &[],
            &[],
            &[],
            &[],
            &[],
            &structural,
            &ArtifactProducers::default(),
        )
        .await
        .expect("provenance upsert must succeed");

        let rows = get_edges_by_dataset(&db, dataset_id).await.expect("query");

        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].data_id, Uuid::nil());
        assert_eq!(
            rows[0].id,
            provenance_edge_id(
                None,
                user_id,
                dataset_id,
                Uuid::nil(),
                source_id,
                "is_a",
                target_id
            ),
        );
    }

    #[tokio::test]
    async fn test_extract_chunks_empty_documents() {
        let storage = Arc::new(MockStorage::new());
        let input = ClassifiedDocuments {
            failures: FailureReport::default(),
            documents: vec![],
            dataset_id: Uuid::new_v4(),
            user_id: None,
            tenant_id: None,
        };

        let registry = LoaderRegistry::default();
        let result = extract_chunks_from_documents(
            &input,
            &*storage,
            100,
            TokenCounterKind::Word,
            TokenCountMode::Span,
            None,
            &registry,
            CognifyConfig::default().failure_policy(),
            None,
        )
        .await
        .unwrap();
        assert!(result.chunks.is_empty());
    }

    #[tokio::test]
    async fn test_dlt_short_circuit() {
        let storage = Arc::new(MockStorage::new());
        let location = storage
            .store(b"  some dlt row content  ", "dlt.txt")
            .await
            .unwrap();

        let doc_id = Uuid::new_v4();
        let mut base = DataPoint::new("DltRowDocument", None);
        base.id = doc_id;
        base.importance_weight = Some(0.7);
        base.set_metadata("index_fields", serde_json::json!(["text"]));
        let doc = Document {
            base,
            document_type: "dlt_row".to_string(),
            name: "dlt.txt".to_string(),
            raw_data_location: location,
            mime_type: "text/plain".to_string(),
            extension: "txt".to_string(),
            data_id: doc_id,
            external_metadata: Some(
                json!({"source": "dlt", "table_name": "orders", "primary_key_value": 42})
                    .to_string(),
            ),
        };

        let input = ClassifiedDocuments {
            failures: FailureReport::default(),
            documents: vec![doc],
            dataset_id: Uuid::new_v4(),
            user_id: None,
            tenant_id: None,
        };

        let registry = LoaderRegistry::default();
        let result = extract_chunks_from_documents(
            &input,
            &*storage,
            100,
            TokenCounterKind::Word,
            TokenCountMode::Span,
            None,
            &registry,
            CognifyConfig::default().failure_policy(),
            None,
        )
        .await
        .unwrap();

        assert_eq!(result.chunks.len(), 1);
        let chunk = &result.chunks[0];
        assert_eq!(chunk.text, "some dlt row content");
        assert_eq!(chunk.cut_type, "dlt_row");
        // The row is its own graph type with Python's `table:pk` name and the
        // id the teardown derives from the document.
        assert_eq!(chunk.base.data_type, "DltRow");
        assert_eq!(chunk.name.as_deref(), Some("orders:42"));
        assert_eq!(chunk.base.id, dlt_row_chunk_id(doc_id));
        assert_eq!(chunk.chunk_index, 0);
        assert_eq!(chunk.document_id, doc_id);
        // importance_weight propagates on the DLT short-circuit path too.
        assert_eq!(chunk.base.importance_weight, Some(0.7));
        // The row inherits its document's name and metadata, as Python's
        // `DltRow(document_name=...)` and the `DocumentChunk` validator do.
        assert_eq!(chunk.document_name.as_deref(), Some("dlt.txt"));
        let metadata: serde_json::Value = serde_json::from_str(
            chunk
                .external_metadata
                .as_deref()
                .expect("a DLT row carries its document's external_metadata"),
        )
        .unwrap();
        assert_eq!(
            metadata,
            json!({"source": "dlt", "table_name": "orders", "primary_key_value": 42})
        );
    }

    // ── Chunk-stage failure collection ─────────────────────────────────
    //
    // The chunk stage is the only producer of file-unit failures: storage
    // `retrieve`, UTF-8 decode, an unregistered document type, and the loader's
    // own `extract` all surface here. `classify_documents` itself is infallible
    // and drops nothing: an item with an unlisted extension is a text document,
    // exactly as in Python, and fails here if its bytes are not UTF-8.

    /// A document type intentionally never registered in
    /// `LoaderRegistry::default()`. The fixture used to say "pdf", but the PDF
    /// loader made that type supported, so this test started invoking the real
    /// PDFium loader on garbage bytes.
    const UNSUPPORTED_DOC_TYPE: &str = "no_such_loader_type_for_test";

    /// Three text documents A, B, C, of which B has an unregistered
    /// `document_type` and therefore fails at the loader dispatch.
    async fn three_documents_with_a_bad_middle(
        storage: &MockStorage,
    ) -> (ClassifiedDocuments, Uuid, Uuid, Uuid) {
        let mut documents = Vec::new();
        let mut ids = Vec::new();
        for (name, doc_type) in [
            ("a.txt", "text"),
            ("b.bin", UNSUPPORTED_DOC_TYPE),
            ("c.txt", "text"),
        ] {
            let location = storage
                .store(b"Alice works at Acme.", name)
                .await
                .expect("MockStorage::store");
            let doc_id = Uuid::new_v4();
            let mut base = DataPoint::new("TextDocument", None);
            base.id = doc_id;
            base.set_metadata("index_fields", serde_json::json!(["text"]));
            documents.push(Document {
                base,
                document_type: doc_type.to_string(),
                name: name.to_string(),
                raw_data_location: location,
                mime_type: "text/plain".to_string(),
                extension: "txt".to_string(),
                data_id: doc_id,
                external_metadata: None,
            });
            ids.push(doc_id);
        }

        (
            ClassifiedDocuments {
                failures: FailureReport::default(),
                documents,
                dataset_id: Uuid::new_v4(),
                user_id: None,
                tenant_id: None,
            },
            ids[0],
            ids[1],
            ids[2],
        )
    }

    async fn run_chunking(
        input: &ClassifiedDocuments,
        storage: &MockStorage,
        config: &CognifyConfig,
    ) -> Result<ExtractedChunks, CognifyError> {
        let registry = LoaderRegistry::default();
        extract_chunks_from_documents(
            input,
            storage,
            100,
            TokenCounterKind::Word,
            TokenCountMode::Span,
            None,
            &registry,
            config.failure_policy(),
            None,
        )
        .await
    }

    /// Replaces the old `test_unsupported_document_type`, which asserted the
    /// raw `UnsupportedDocumentType` error. Under the default policy the stage
    /// still aborts at the first failure — but the failure is now *reported*:
    /// the error carries which file failed, with the original message intact,
    /// and names the file that was never reached.
    #[tokio::test]
    async fn chunking_failure_aborts_and_reports_under_the_default_policy() {
        let storage = MockStorage::new();
        let (input, _a, b, c) = three_documents_with_a_bad_middle(&storage).await;

        let err = run_chunking(
            &input,
            &storage,
            &CognifyConfig::default().with_rollback_scope(RollbackScope::WholeRun),
        )
        .await
        .expect_err("the default policy still aborts");

        let CognifyError::RunFailed { report } = err else {
            panic!("expected RunFailed, got: {err:?}");
        };
        assert_eq!(report.entries().len(), 1);
        let entry = &report.entries()[0];
        assert_eq!(entry.stage, FailureStage::Chunking);
        assert_eq!(entry.data_id, b);
        assert!(entry.chunk_id.is_none(), "chunking fails whole files");
        assert!(
            entry.error.contains("Unsupported document type"),
            "the original message must survive: {}",
            entry.error
        );
        assert_eq!(
            report.failed_items().iter().copied().collect::<Vec<_>>(),
            [b]
        );
        assert_eq!(
            report.unreached_items().iter().copied().collect::<Vec<_>>(),
            [c],
            "C was never attempted"
        );
    }

    /// `RunToEnd` collects the failure and keeps going, so the run learns about
    /// every bad file in one pass.
    #[tokio::test]
    async fn chunking_failure_is_collected_under_run_to_end() {
        let storage = MockStorage::new();
        let (input, a, b, c) = three_documents_with_a_bad_middle(&storage).await;

        let result = run_chunking(
            &input,
            &storage,
            &CognifyConfig::default().with_failure_stop(FailureStop::RunToEnd),
        )
        .await
        .expect("RunToEnd collects rather than propagates");

        let doc_ids: Vec<Uuid> = result.documents.iter().map(|d| d.base.id).collect();
        assert_eq!(
            doc_ids,
            vec![a, c],
            "the failed file contributes no Document"
        );
        assert!(
            result.chunks.iter().all(|c| c.document_id != b),
            "…and no chunks either"
        );
        assert_eq!(result.failures.total(), 1);
        assert_eq!(
            result
                .failures
                .failed_items()
                .iter()
                .copied()
                .collect::<Vec<_>>(),
            [b]
        );
        assert!(
            result.failures.unreached_items().is_empty(),
            "nothing was left unattempted"
        );
    }

    /// `FailFast` + `FailedItems` stops spending immediately but hands back
    /// what already completed, so the complete files can still be persisted.
    #[tokio::test]
    async fn chunking_failure_keeps_earlier_files_under_fail_fast_failed_items() {
        let storage = MockStorage::new();
        let (input, a, b, c) = three_documents_with_a_bad_middle(&storage).await;

        let result = run_chunking(
            &input,
            &storage,
            &CognifyConfig::default().with_rollback_scope(RollbackScope::FailedItems),
        )
        .await
        .expect("FailedItems keeps the completed work");

        let doc_ids: Vec<Uuid> = result.documents.iter().map(|d| d.base.id).collect();
        assert_eq!(doc_ids, vec![a], "only the file that fully completed");
        assert!(result.chunks.iter().all(|chunk| chunk.document_id == a));
        assert_eq!(
            result
                .failures
                .failed_items()
                .iter()
                .copied()
                .collect::<Vec<_>>(),
            [b]
        );
        assert_eq!(
            result
                .failures
                .unreached_items()
                .iter()
                .copied()
                .collect::<Vec<_>>(),
            [c]
        );
    }

    /// The ratio denominators are set exactly once per run, by the only stage
    /// that knows both counts — including on the abort paths.
    #[tokio::test]
    async fn chunking_totals_are_recorded_once() {
        let storage = MockStorage::new();
        let (input, _a, _b, _c) = three_documents_with_a_bad_middle(&storage).await;

        let result = run_chunking(
            &input,
            &storage,
            &CognifyConfig::default().with_failure_stop(FailureStop::RunToEnd),
        )
        .await
        .expect("RunToEnd");
        assert_eq!(result.failures.total_items(), 3);
        assert_eq!(result.failures.total_chunks(), result.chunks.len());

        let err = run_chunking(
            &input,
            &storage,
            &CognifyConfig::default().with_rollback_scope(RollbackScope::WholeRun),
        )
        .await
        .expect_err("default aborts");
        let CognifyError::RunFailed { report } = err else {
            panic!("expected RunFailed");
        };
        assert_eq!(report.total_items(), 3, "even on the fatal path");
    }

    #[test]
    fn test_classify_documents_preserves_dataset_id() {
        let dataset_id = Uuid::new_v4();
        let input = CognifyInput {
            data_items: vec![],
            dataset_id,
            user_id: None,
            tenant_id: None,
        };
        let result = classify_documents(&input, FailurePolicy::default()).unwrap();
        assert_eq!(result.dataset_id, dataset_id);
    }

    // ── Provenance guard and ID tests ───────────────────────────────────

    #[test]
    fn provenance_node_id_works_with_none_tenant() {
        let user_id = Uuid::parse_str("00000000-0000-0000-0000-000000000001").unwrap();
        let dataset_id = Uuid::parse_str("00000000-0000-0000-0000-000000000002").unwrap();
        let data_id = Uuid::parse_str("00000000-0000-0000-0000-000000000003").unwrap();
        let node_id = Uuid::parse_str("00000000-0000-0000-0000-000000000004").unwrap();

        // Must not panic with None tenant
        let id = provenance_node_id(None, user_id, dataset_id, data_id, node_id);

        // Matches Python's str(None) → "None" in the UUID5 input
        let expected_input = format!("None{user_id}{dataset_id}{data_id}{node_id}");
        let expected = Uuid::new_v5(&Uuid::NAMESPACE_OID, expected_input.as_bytes());
        assert_eq!(id, expected);
    }

    #[test]
    fn provenance_node_id_with_real_tenant_differs_from_none() {
        let user_id = Uuid::parse_str("00000000-0000-0000-0000-000000000001").unwrap();
        let dataset_id = Uuid::parse_str("00000000-0000-0000-0000-000000000002").unwrap();
        let data_id = Uuid::parse_str("00000000-0000-0000-0000-000000000003").unwrap();
        let node_id = Uuid::parse_str("00000000-0000-0000-0000-000000000004").unwrap();
        let tenant_id = Uuid::parse_str("00000000-0000-0000-0000-000000000005").unwrap();

        let id_none = provenance_node_id(None, user_id, dataset_id, data_id, node_id);
        let id_real = provenance_node_id(Some(tenant_id), user_id, dataset_id, data_id, node_id);
        assert_ne!(id_none, id_real);
    }

    /// Pins the edge id formula, which now carries `data_id` between the
    /// dataset and the source — a deliberate divergence from Python, whose
    /// `upsert_edges` omits it (see [`provenance_edge_id`]).
    ///
    /// The second assertion is the one the whole per-producer design rests on:
    /// two data items must yield two different ids, or the rows would collide
    /// on the primary key and only one owner would survive.
    #[test]
    fn provenance_edge_id_works_with_none_tenant() {
        let user_id = Uuid::parse_str("00000000-0000-0000-0000-000000000001").unwrap();
        let dataset_id = Uuid::parse_str("00000000-0000-0000-0000-000000000002").unwrap();
        let data_id = Uuid::parse_str("00000000-0000-0000-0000-000000000005").unwrap();
        let source_id = Uuid::parse_str("00000000-0000-0000-0000-000000000003").unwrap();
        let target_id = Uuid::parse_str("00000000-0000-0000-0000-000000000004").unwrap();

        let id = provenance_edge_id(
            None,
            user_id,
            dataset_id,
            data_id,
            source_id,
            "relates_to",
            target_id,
        );

        let expected_input =
            format!("None{user_id}{dataset_id}{data_id}{source_id}relates_to{target_id}");
        let expected = Uuid::new_v5(&Uuid::NAMESPACE_OID, expected_input.as_bytes());
        assert_eq!(id, expected);

        let other_data_id = Uuid::parse_str("00000000-0000-0000-0000-000000000006").unwrap();
        assert_ne!(
            id,
            provenance_edge_id(
                None,
                user_id,
                dataset_id,
                other_data_id,
                source_id,
                "relates_to",
                target_id,
            ),
            "two owners of one edge must get two rows, not one collision"
        );
    }

    /// The provenance guard must fire when db + user_id are present,
    /// even if tenant_id is None.  This matches Python's
    /// `if user and dataset and data:` which doesn't check tenant.
    #[test]
    fn dlt_fk_rel_name_always_includes_ref_col_separator() {
        // Python: rel_name = f"{table_name}:{fk_col}->{ref_table}:{ref_col}"
        // This always includes the colon before ref_col, even when ref_col is empty.

        // Case 1: non-empty ref_col
        let table_name = "orders";
        let fk_col = "customer_id";
        let ref_table = "customers";
        let ref_col = "id";
        let rel_name = format!("{table_name}:{fk_col}->{ref_table}:{ref_col}");
        assert_eq!(rel_name, "orders:customer_id->customers:id");

        let rel_id = Uuid::new_v5(&Uuid::NAMESPACE_OID, format!("dlt:{rel_name}").as_bytes());
        let expected_id = Uuid::new_v5(
            &Uuid::NAMESPACE_OID,
            b"dlt:orders:customer_id->customers:id",
        );
        assert_eq!(rel_id, expected_id);

        // Case 2: empty ref_col -- must still include trailing colon
        let ref_col_empty = "";
        let rel_name_empty = format!("{table_name}:{fk_col}->{ref_table}:{ref_col_empty}");
        assert_eq!(
            rel_name_empty, "orders:customer_id->customers:",
            "rel_name must include trailing colon even when ref_col is empty"
        );

        let rel_id_empty = Uuid::new_v5(
            &Uuid::NAMESPACE_OID,
            format!("dlt:{rel_name_empty}").as_bytes(),
        );
        let expected_id_empty =
            Uuid::new_v5(&Uuid::NAMESPACE_OID, b"dlt:orders:customer_id->customers:");
        assert_eq!(rel_id_empty, expected_id_empty);

        // Verify the two IDs differ (trailing colon changes the UUID5 seed)
        assert_ne!(
            rel_id, rel_id_empty,
            "non-empty and empty ref_col must produce different UUIDs"
        );
    }

    #[test]
    fn provenance_guard_does_not_require_tenant_id() {
        // Simulate the guard condition from cognify():
        //   if let (Some(db), Some(user_id)) = (&db, input.user_id)
        let db: Option<u8> = Some(1); // stand-in for Some(db)
        let user_id: Option<Uuid> = Some(Uuid::new_v4());
        let tenant_id: Option<Uuid> = None;

        let guard_fires = matches!((&db, user_id), (Some(_), Some(_)));
        assert!(
            guard_fires,
            "Provenance guard must fire when db + user_id are present, regardless of tenant_id"
        );

        // Also verify the old (broken) guard would NOT fire
        let old_guard_fires = matches!((&db, user_id, tenant_id), (Some(_), Some(_), Some(_)));
        assert!(
            !old_guard_fires,
            "The old 3-way guard should NOT fire when tenant_id is None"
        );
    }

    fn test_document_with_metadata(doc_id: Uuid, external_metadata: Option<String>) -> Document {
        let mut base = DataPoint::new("TextDocument", None);
        base.id = doc_id;
        Document {
            base,
            document_type: "text".to_string(),
            name: "test.txt".to_string(),
            raw_data_location: "file:///tmp/test.txt".to_string(),
            mime_type: "text/plain".to_string(),
            extension: "txt".to_string(),
            data_id: doc_id,
            external_metadata,
        }
    }

    fn test_chunk(chunk_id: Uuid, doc_id: Uuid, text: &str) -> DocumentChunk {
        DocumentChunk::new(
            chunk_id,
            text.to_string(),
            text.split_whitespace().count(),
            0,
            "paragraph_end".to_string(),
            doc_id,
        )
    }

    fn test_entity(name: &str, entity_type_id: Uuid) -> GraphNodePair {
        let mut entity_base = DataPoint::new("Entity", None);
        entity_base.id = Uuid::new_v4();
        let entity = cognee_models::Entity {
            base: entity_base,
            name: name.to_string(),
            is_a: None,
            extra_types: Vec::new(),
            description: format!("description of {name}"),
        };

        let mut type_base = DataPoint::new("EntityType", None);
        type_base.id = entity_type_id;
        let entity_type = cognee_models::EntityType {
            base: type_base,
            name: "Generic".to_string(),
            description: "Generic type".to_string(),
        };

        GraphNodePair::new(entity, Some(entity_type))
    }

    // index_data_points reuses the vectors produced by generate_embeddings, so
    // chunks/entities/summaries are embedded once. Only the entity-type name is
    // embedded inside index_data_points, for 6 embedded texts in total.
    #[tokio::test]
    async fn embedding_reuse_avoids_double_pass() {
        use cognee_embedding::MockEmbeddingEngine;
        use cognee_vector::MockVectorDB;

        let engine = Arc::new(MockEmbeddingEngine::new(8));
        let engine_dyn: Arc<dyn EmbeddingEngine> = engine.clone();
        let vector: Arc<dyn VectorDB> = Arc::new(MockVectorDB::new());

        let doc_id = Uuid::new_v4();
        let chunks = vec![
            test_chunk(Uuid::new_v4(), doc_id, "first chunk text"),
            test_chunk(Uuid::new_v4(), doc_id, "second chunk text"),
        ];

        // Both entities share one EntityType id, so dedup embeds a single type.
        let shared_type_id = Uuid::new_v4();
        let entities = vec![
            test_entity("Alice", shared_type_id),
            test_entity("Bob", shared_type_id),
        ];

        let summaries = vec![TextSummary::new(
            chunks[0].base.id,
            "a summary".to_string(),
            None,
            "mock-model".to_string(),
        )];

        let dataset_id = Uuid::new_v4();

        // 2 chunks + 2 entities + 1 summary = 5 texts.
        let embeddings = generate_embeddings(&chunks, &entities, &summaries, engine_dyn.clone())
            .await
            .unwrap();
        assert_eq!(embeddings.len(), 5);
        assert_eq!(engine.embedded_text_count(), 5);

        index_data_points(
            &chunks,
            &entities,
            &summaries,
            &[],
            &[],
            dataset_id,
            engine_dyn,
            vector,
            &embeddings,
        )
        .await
        .unwrap();

        // 5 from generate_embeddings + 1 entity-type (not precomputed) = 6.
        assert_eq!(engine.embedded_text_count(), 6);
    }

    /// DLT rows index into `DltRow_text`, never `DocumentChunk_text`, with a
    /// Python-shaped payload; a mixed batch fills both collections.
    #[tokio::test]
    async fn index_data_points_routes_dlt_rows_to_their_own_collection() {
        use cognee_embedding::MockEmbeddingEngine;
        use cognee_vector::MockVectorDB;

        let engine: Arc<dyn EmbeddingEngine> = Arc::new(MockEmbeddingEngine::new(8));
        let vector = Arc::new(MockVectorDB::new());
        let doc_id = Uuid::new_v4();
        let plain = test_chunk(Uuid::new_v4(), doc_id, "plain document chunk");
        let row_metadata =
            json!({"source": "dlt", "table_name": "orders", "primary_key_value": 42});
        let mut row_document =
            test_document_with_metadata(Uuid::new_v4(), Some(row_metadata.to_string()));
        row_document.base.data_type = "DltRowDocument".to_string();
        row_document.document_type = "dlt_row".to_string();
        row_document.name = "orders.txt".to_string();
        let mut row = DocumentChunk::dlt_row(
            Uuid::new_v4(),
            "orders:42".to_string(),
            "Table: orders\nRow Data:\n  id: 42".to_string(),
            5,
            0,
            row_document.base.id,
        );
        row.base.importance_weight = Some(0.9);
        row.base.belongs_to_set = Some(vec![json!("crm")]);
        DocumentChunk::inherit_document_refs(std::slice::from_mut(&mut row), &row_document);
        let dataset_id = Uuid::new_v4();

        let stats = index_data_points(
            &[plain.clone(), row.clone()],
            &[],
            &[],
            &[row_document],
            &[],
            dataset_id,
            engine,
            vector.clone(),
            &[],
        )
        .await
        .unwrap();

        assert_eq!(
            vector
                .collection_size("DocumentChunk", "text")
                .await
                .unwrap(),
            1
        );
        assert_eq!(vector.collection_size("DltRow", "text").await.unwrap(), 1);
        assert!(
            vector
                .get_payload("DocumentChunk", "text", row.base.id)
                .is_none(),
            "a DLT row must not appear in DocumentChunk_text"
        );
        let payload = vector
            .get_payload("DltRow", "text", row.base.id)
            .expect("row payload");
        assert_eq!(payload["text"], row.text);
        assert_eq!(payload["document_id"], row.document_id.to_string());
        assert_eq!(payload["dataset_id"], dataset_id.to_string());
        assert_eq!(payload["importance_weight"], 0.9);
        assert_eq!(payload["belongs_to_set"], json!(["crm"]));
        // The same `IndexSchema` row as `DocumentChunk_text`: the document's
        // display name and the row's copy of its metadata (SDK-1828), and no
        // `source_chunk_id`, which Python's `DltRow` does not have either.
        assert_eq!(payload["document_name"], "orders.txt");
        let stored_metadata: serde_json::Value = serde_json::from_str(
            payload["external_metadata"]
                .as_str()
                .expect("external_metadata is stored as JSON text"),
        )
        .unwrap();
        assert_eq!(stored_metadata, row_metadata);
        assert_eq!(payload["source_chunk_id"], serde_json::Value::Null);
        for key in ["name", "cut_type", "chunk_size"] {
            assert!(
                !payload.contains_key(key),
                "`{key}` is not an IndexSchema key"
            );
        }
        assert_eq!(stats.get("DltRow", "text"), 1);
        assert_eq!(stats.get("DocumentChunk", "text"), 1);
        assert_eq!(stats.get("DltRowDocument", "name"), 1);
        assert_eq!(stats.get("TextDocument", "name"), 0);
    }

    /// A chunk indexed without its document in `documents` (a later persist
    /// group drops a document an earlier one wrote) keeps the `document_name`
    /// it inherited, rather than storing `null`.
    #[tokio::test]
    async fn index_data_points_takes_document_name_from_the_chunk() {
        use cognee_embedding::MockEmbeddingEngine;
        use cognee_vector::MockVectorDB;

        let engine: Arc<dyn EmbeddingEngine> = Arc::new(MockEmbeddingEngine::new(8));
        let vector = Arc::new(MockVectorDB::new());
        let mut row_document =
            test_document_with_metadata(Uuid::new_v4(), Some(json!({"source": "dlt"}).to_string()));
        row_document.base.data_type = "DltRowDocument".to_string();
        row_document.document_type = "dlt_row".to_string();
        row_document.name = "orders.txt".to_string();
        let mut row = DocumentChunk::dlt_row(
            Uuid::new_v4(),
            "orders:42".to_string(),
            "Table: orders\nRow Data:\n  id: 42".to_string(),
            5,
            0,
            row_document.base.id,
        );
        DocumentChunk::inherit_document_refs(std::slice::from_mut(&mut row), &row_document);
        let mut plain = test_chunk(Uuid::new_v4(), Uuid::new_v4(), "plain document chunk");
        plain.document_name = Some("notes.txt".to_string());

        index_data_points(
            &[plain.clone(), row.clone()],
            &[],
            &[],
            &[],
            &[],
            Uuid::new_v4(),
            engine,
            vector.clone(),
            &[],
        )
        .await
        .unwrap();

        let row_payload = vector
            .get_payload("DltRow", "text", row.base.id)
            .expect("row payload");
        assert_eq!(row_payload["document_name"], "orders.txt");
        let plain_payload = vector
            .get_payload("DocumentChunk", "text", plain.base.id)
            .expect("chunk payload");
        assert_eq!(plain_payload["document_name"], "notes.txt");
    }

    /// Delegates to [`cognee_vector::MockVectorDB`] and logs every bulk-scope
    /// call, announcement and `index_points` batch, in order.
    struct RecordingVectorDb {
        inner: cognee_vector::MockVectorDB,
        log: std::sync::Mutex<Vec<String>>,
    }

    impl RecordingVectorDb {
        fn new() -> Self {
            Self {
                inner: cognee_vector::MockVectorDB::new(),
                log: std::sync::Mutex::new(Vec::new()),
            }
        }

        fn push(&self, entry: String) {
            self.log.lock().unwrap().push(entry); // lock poison is unrecoverable
        }

        fn log(&self) -> Vec<String> {
            self.log.lock().unwrap().clone() // lock poison is unrecoverable
        }
    }

    #[async_trait::async_trait]
    impl VectorDB for RecordingVectorDb {
        async fn create_collection(
            &self,
            data_type: &str,
            field_name: &str,
            dimension: usize,
        ) -> cognee_vector::VectorDBResult<()> {
            self.inner
                .create_collection(data_type, field_name, dimension)
                .await
        }
        async fn has_collection(
            &self,
            data_type: &str,
            field_name: &str,
        ) -> cognee_vector::VectorDBResult<bool> {
            self.inner.has_collection(data_type, field_name).await
        }
        async fn index_points(
            &self,
            data_type: &str,
            field_name: &str,
            points: &[VectorPoint],
        ) -> cognee_vector::VectorDBResult<()> {
            self.push(format!("index {data_type}_{field_name} {}", points.len()));
            self.inner.index_points(data_type, field_name, points).await
        }
        async fn search_similar(
            &self,
            data_type: &str,
            field_name: &str,
            query_vector: &[f32],
            top_k: usize,
        ) -> cognee_vector::VectorDBResult<Vec<cognee_vector::SearchResult>> {
            self.inner
                .search_similar(data_type, field_name, query_vector, top_k)
                .await
        }
        async fn delete_collection(
            &self,
            data_type: &str,
            field_name: &str,
        ) -> cognee_vector::VectorDBResult<()> {
            self.inner.delete_collection(data_type, field_name).await
        }
        async fn retrieve(
            &self,
            data_type: &str,
            field_name: &str,
            ids: &[Uuid],
        ) -> cognee_vector::VectorDBResult<Vec<cognee_vector::SearchResult>> {
            self.inner.retrieve(data_type, field_name, ids).await
        }
        async fn collection_size(
            &self,
            data_type: &str,
            field_name: &str,
        ) -> cognee_vector::VectorDBResult<usize> {
            self.inner.collection_size(data_type, field_name).await
        }
        async fn begin_bulk_load(&self) -> cognee_vector::VectorDBResult<()> {
            self.push("begin".to_string());
            Ok(())
        }
        async fn end_bulk_load(&self) -> cognee_vector::VectorDBResult<()> {
            self.push("end".to_string());
            Ok(())
        }
        fn abandon_bulk_load(&self) {
            self.push("abandon".to_string());
        }
        async fn announce_bulk_write(
            &self,
            data_type: &str,
            field_name: &str,
            points: usize,
        ) -> cognee_vector::VectorDBResult<()> {
            self.push(format!("announce {data_type}_{field_name} {points}"));
            Ok(())
        }
    }

    /// Fixture for the windowing tests: 5 chunks, 3 entities over 2 entity
    /// types, 5 summaries and 3 documents of one type.
    fn windowing_fixture() -> (
        Vec<DocumentChunk>,
        Vec<GraphNodePair>,
        Vec<TextSummary>,
        Vec<Document>,
    ) {
        let doc_id = Uuid::new_v4();
        let chunks: Vec<_> = (0..5)
            .map(|i| test_chunk(Uuid::new_v4(), doc_id, &format!("chunk {i}")))
            .collect();
        let (type_a, type_b) = (Uuid::new_v4(), Uuid::new_v4());
        let entities = vec![
            test_entity("Alice", type_a),
            test_entity("Bob", type_b),
            test_entity("Carol", type_a),
        ];
        let summaries = chunks
            .iter()
            .map(|c| {
                TextSummary::new(
                    c.base.id,
                    format!("summary of {}", c.text),
                    None,
                    "mock-model".to_string(),
                )
            })
            .collect();
        let documents = (0..3)
            .map(|_| test_document_with_metadata(Uuid::new_v4(), None))
            .collect();
        (chunks, entities, summaries, documents)
    }

    /// SDK-1039 P7 (extraction-v-01): the engine's configured batch size drives
    /// how cognify batches embedding requests, whatever the index window is.
    #[tokio::test]
    async fn index_data_points_embeds_in_batches_of_the_engine_batch_size() {
        use cognee_embedding::{EmbeddingResult, MockEmbeddingEngine};

        struct BatchRecorder {
            inner: MockEmbeddingEngine,
            sizes: std::sync::Mutex<Vec<usize>>,
        }
        #[async_trait::async_trait]
        impl EmbeddingEngine for BatchRecorder {
            async fn embed(&self, texts: &[&str]) -> EmbeddingResult<Vec<Vec<f32>>> {
                // lock poison is unrecoverable
                self.sizes.lock().expect("lock").push(texts.len());
                self.inner.embed(texts).await
            }
            fn dimension(&self) -> usize {
                self.inner.dimension()
            }
            fn batch_size(&self) -> usize {
                self.inner.batch_size()
            }
            fn max_sequence_length(&self) -> usize {
                self.inner.max_sequence_length()
            }
        }

        let (chunks, entities, summaries, documents) = windowing_fixture();
        let recorder = Arc::new(BatchRecorder {
            inner: MockEmbeddingEngine::with_batch_size(8, 3),
            sizes: std::sync::Mutex::new(Vec::new()),
        });
        let engine: Arc<dyn EmbeddingEngine> = recorder.clone();
        // A window far larger than the batch size: only the batch size may cut.
        index_data_points_windowed(
            &chunks,
            &entities,
            &summaries,
            &documents,
            &[],
            Uuid::new_v4(),
            engine,
            Arc::new(RecordingVectorDb::new()),
            &[],
            1000,
        )
        .await
        .unwrap();

        let sizes = recorder.sizes.lock().expect("lock").clone();
        assert!(!sizes.is_empty());
        assert!(
            sizes.iter().all(|n| (1..=3).contains(n)),
            "every embed() call carries at most the engine batch size, got {sizes:?}"
        );
        assert!(sizes.contains(&3), "full batches are used: {sizes:?}");
    }

    /// SDK-507: a collection is embedded and written in windows, each
    /// collection announced once with its whole size first — and what lands
    /// in the store is exactly what one call per collection wrote.
    #[tokio::test]
    async fn index_data_points_writes_each_collection_in_announced_windows() {
        use cognee_embedding::MockEmbeddingEngine;

        let (chunks, entities, summaries, documents) = windowing_fixture();
        let dataset_id = Uuid::new_v4();
        let run = |window: usize| {
            let (chunks, entities, summaries, documents) =
                (&chunks, &entities, &summaries, &documents);
            async move {
                let store = Arc::new(RecordingVectorDb::new());
                let engine: Arc<dyn EmbeddingEngine> = Arc::new(MockEmbeddingEngine::new(8));
                index_data_points_windowed(
                    chunks,
                    entities,
                    summaries,
                    documents,
                    &[],
                    dataset_id,
                    engine,
                    store.clone(),
                    &[],
                    window,
                )
                .await
                .unwrap();
                store
            }
        };

        let windowed = run(2).await;
        let doc_type = documents[0].base.data_type.clone();
        let doc_coll = format!("{doc_type}_name");
        let expected: Vec<String> = [
            ("DocumentChunk_text", vec![2, 2, 1]),
            ("Entity_name", vec![2, 1]),
            ("EntityType_name", vec![2]),
            ("TextSummary_text", vec![2, 2, 1]),
            (doc_coll.as_str(), vec![2, 1]),
        ]
        .into_iter()
        .flat_map(|(coll, batches)| {
            let total: usize = batches.iter().sum();
            std::iter::once(format!("announce {coll} {total}")).chain(
                batches
                    .into_iter()
                    .map(move |n| format!("index {coll} {n}")),
            )
        })
        .collect();
        assert_eq!(windowed.log(), expected);

        // Windowing changes how the points travel, not what is stored.
        let whole = run(usize::MAX).await;
        let stored = [
            (
                "DocumentChunk",
                "text",
                chunks.iter().map(|c| c.base.id).collect::<Vec<_>>(),
            ),
            (
                "Entity",
                "name",
                entities.iter().map(|e| e.entity.base.id).collect(),
            ),
            (
                "TextSummary",
                "text",
                summaries.iter().map(|s| s.base.id).collect(),
            ),
            (
                doc_type.as_str(),
                "name",
                documents.iter().map(|d| d.base.id).collect(),
            ),
        ];
        for (data_type, field, ids) in stored {
            for id in ids {
                // `created_at` / `updated_at` are the write time, as in Python's
                // `IndexSchema`, so they differ between the two runs.
                let untimed = |payload: Option<HashMap<String, serde_json::Value>>| {
                    payload.map(|mut p| {
                        p.remove("created_at");
                        p.remove("updated_at");
                        p
                    })
                };
                let a = untimed(windowed.inner.get_payload(data_type, field, id));
                assert!(a.is_some(), "{data_type}_{field} {id} was not written");
                assert_eq!(a, untimed(whole.inner.get_payload(data_type, field, id)));
            }
        }
    }

    /// The window loop runs inside a bulk-load scope of `index_data_points`'
    /// own, finished rather than abandoned, so a task run outside `cognify`'s
    /// scope still gets the size-based index decision the announcements feed.
    #[tokio::test]
    async fn index_data_points_holds_one_scope_around_every_write() {
        use cognee_embedding::MockEmbeddingEngine;

        let (chunks, entities, summaries, documents) = windowing_fixture();
        let store = Arc::new(RecordingVectorDb::new());
        index_data_points(
            &chunks,
            &entities,
            &summaries,
            &documents,
            &[],
            Uuid::new_v4(),
            Arc::new(MockEmbeddingEngine::new(8)),
            store.clone(),
            &[],
        )
        .await
        .unwrap();

        let log = store.log();
        assert_eq!(log.first().map(String::as_str), Some("begin"));
        assert_eq!(log.last().map(String::as_str), Some("end"));
        assert_eq!(
            log.iter().filter(|e| *e == "begin" || *e == "end").count(),
            2
        );
        assert!(!log.contains(&"abandon".to_string()));
    }

    // The TextSummary vector payload carries `source_chunk_id`, so the hybrid
    // pairing algorithm can join a summary hit to its source chunk. The old
    // Rust-only `chunk_id` copy is gone (SDK-1039): Python's `IndexSchema` row
    // has no such key, and nothing reads it.
    #[tokio::test]
    async fn summary_payload_carries_source_chunk_id_only() {
        use cognee_embedding::MockEmbeddingEngine;
        use cognee_vector::MockVectorDB;

        let engine = Arc::new(MockEmbeddingEngine::new(8));
        let engine_dyn: Arc<dyn EmbeddingEngine> = engine.clone();
        let mock = Arc::new(MockVectorDB::new());
        let vector: Arc<dyn VectorDB> = mock.clone();

        let doc_id = Uuid::new_v4();
        let chunks = vec![test_chunk(Uuid::new_v4(), doc_id, "chunk text")];

        let chunk_id = chunks[0].base.id;
        let summaries = vec![TextSummary::new(
            chunk_id,
            "a summary".to_string(),
            None,
            "mock-model".to_string(),
        )];
        let summary_id = summaries[0].base.id;

        let dataset_id = Uuid::new_v4();

        let embeddings = generate_embeddings(&chunks, &[], &summaries, engine_dyn.clone())
            .await
            .unwrap();

        index_data_points(
            &chunks,
            &[],
            &summaries,
            &[],
            &[],
            dataset_id,
            engine_dyn,
            vector,
            &embeddings,
        )
        .await
        .unwrap();

        let payload = mock
            .get_payload("TextSummary", "text", summary_id)
            .expect("summary point must be indexed");

        let expected = json!(chunk_id.to_string());
        assert_eq!(payload.get("source_chunk_id"), Some(&expected));
        assert!(!payload.contains_key("chunk_id"), "{payload:?}");
    }

    // Entity and EntityType vector payloads carry the indexed name as `text`,
    // as Python's `IndexSchema` does. The hybrid retriever names an entity from
    // this key; without it every entity rendered as its bare UUID.
    #[tokio::test]
    async fn entity_payloads_carry_the_indexed_name_as_text() {
        use cognee_embedding::MockEmbeddingEngine;
        use cognee_vector::MockVectorDB;

        let engine: Arc<dyn EmbeddingEngine> = Arc::new(MockEmbeddingEngine::new(8));
        let mock = Arc::new(MockVectorDB::new());
        let vector: Arc<dyn VectorDB> = mock.clone();

        let type_id = Uuid::new_v4();
        let entities = vec![test_entity("Apple Inc.", type_id)];
        let entity_id = entities[0].entity.base.id;

        let embeddings = generate_embeddings(&[], &entities, &[], engine.clone())
            .await
            .unwrap();
        index_data_points(
            &[],
            &entities,
            &[],
            &[],
            &[],
            Uuid::new_v4(),
            engine,
            vector,
            &embeddings,
        )
        .await
        .unwrap();

        let entity_payload = mock
            .get_payload("Entity", "name", entity_id)
            .expect("entity point must be indexed");
        assert_eq!(entity_payload.get("text"), Some(&json!("Apple Inc.")));

        let type_payload = mock
            .get_payload("EntityType", "name", type_id)
            .expect("entity type point must be indexed");
        assert_eq!(type_payload.get("text"), Some(&json!("Generic")));
    }

    /// Rows a real Python run stored, one per collection (see the fixture
    /// directory's README). The pgvector dump is the full `IndexSchema` dump,
    /// `metadata` included, which is what the payload builder emits before an
    /// adapter applies its own write rules.
    fn python_index_schema_rows() -> serde_json::Map<String, serde_json::Value> {
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../tests/fixtures/index_schema/python_pgvector_payloads.json"
        ))
        .unwrap();
        fixture["collections"].as_object().unwrap().clone()
    }

    fn json_kind(value: &serde_json::Value) -> &'static str {
        match value {
            serde_json::Value::Null => "null",
            serde_json::Value::Bool(_) => "bool",
            serde_json::Value::Number(_) => "number",
            serde_json::Value::String(_) => "string",
            serde_json::Value::Array(_) => "array",
            serde_json::Value::Object(_) => "object",
        }
    }

    /// SDK-1039 part B: every cognify index site writes Python's stored
    /// `IndexSchema` row — the same key set, `null` where Python has `null`, the
    /// same IndexSchema defaults — plus only the documented Rust-only keys.
    #[tokio::test]
    async fn every_index_site_writes_python_index_schema_rows() {
        use cognee_embedding::MockEmbeddingEngine;
        use cognee_vector::MockVectorDB;

        let engine: Arc<dyn EmbeddingEngine> = Arc::new(MockEmbeddingEngine::new(8));
        let mock = Arc::new(MockVectorDB::new());
        let vector: Arc<dyn VectorDB> = mock.clone();

        let doc_id = Uuid::new_v4();
        let document =
            test_document_with_metadata(doc_id, Some(r#"{"source": "fixture"}"#.to_string()));
        let mut chunk = test_chunk(Uuid::new_v4(), doc_id, "Alice works at Acme.");
        // Provenance the pipeline stamps on the source point; IndexSchema rows
        // carry their defaults instead.
        chunk.base.source_pipeline = Some("cognify_pipeline".into());
        chunk.base.source_task = Some("extract_chunks_from_documents".into());
        chunk.base.topological_rank = Some(2);
        chunk.base.version = 4;
        // The document's metadata as the chunk stage copies it.
        chunk.external_metadata =
            cognee_models::normalize_external_metadata(document.external_metadata.as_deref());
        chunk.base.importance_weight = Some(0.7);
        chunk.base.belongs_to_set = Some(vec![
            json!({"id": Uuid::new_v4().to_string(), "name": "fixture_set", "type": "NodeSet"}),
        ]);
        let entities = vec![test_entity("Alice", Uuid::new_v4())];
        let mut summary = TextSummary::new(
            chunk.base.id,
            "Alice is employed by Acme.".to_string(),
            None,
            "mock-model".to_string(),
        );
        summary.base.importance_weight = Some(0.7);
        let mut document = document;
        document.base.importance_weight = Some(0.7);
        let dataset_id = Uuid::new_v4();
        let edge_type = EdgeType::new_deterministic("works_at", Some(dataset_id));

        index_data_points(
            std::slice::from_ref(&chunk),
            &entities,
            std::slice::from_ref(&summary),
            std::slice::from_ref(&document),
            std::slice::from_ref(&edge_type),
            dataset_id,
            engine,
            vector,
            &[],
        )
        .await
        .unwrap();

        let ids = [
            ("DocumentChunk_text", chunk.base.id),
            ("Entity_name", entities[0].entity.base.id),
            (
                "EntityType_name",
                entities[0].entity_type.as_ref().unwrap().base.id,
            ),
            ("TextSummary_text", summary.base.id),
            ("EdgeType_relationship_name", edge_type.base.id),
            ("TextDocument_name", doc_id),
        ];
        let python = python_index_schema_rows();
        assert_eq!(python.len(), ids.len(), "a collection is not covered");

        for (collection, id) in ids {
            let (data_type, field) = collection.split_once('_').unwrap();
            let rust = mock
                .get_payload(data_type, field, id)
                .unwrap_or_else(|| panic!("{collection} was not written"));
            let py = python[collection].as_object().unwrap();

            let mut rust_keys: Vec<&str> = rust.keys().map(String::as_str).collect();
            rust_keys.sort_unstable();
            let mut expected: Vec<&str> = py
                .keys()
                .map(String::as_str)
                .chain(cognee_models::RUST_ONLY_PAYLOAD_KEYS.iter().copied())
                .collect();
            expected.sort_unstable();
            assert_eq!(rust_keys, expected, "{collection}: key set");
            assert_eq!(rust["dataset_id"], json!(dataset_id.to_string()));

            for (key, py_value) in py {
                // The chunk carries its document's metadata, as Python's does.
                if collection == "DocumentChunk_text" && key == "external_metadata" {
                    assert_eq!(&rust[key], py_value);
                    continue;
                }
                assert_eq!(
                    json_kind(&rust[key]),
                    json_kind(py_value),
                    "{collection}.{key}: {} vs Python {py_value}",
                    rust[key]
                );
            }
            // The IndexSchema defaults, and the values copied from fixtures
            // built alike on both sides (importance 0.7 on the document, chunk
            // and summary; the 0.5 default elsewhere).
            for key in [
                "type",
                "version",
                "topological_rank",
                "ontology_valid",
                "ontology_uri",
                "source_pipeline",
                "source_task",
                "source_node_set",
                "source_user",
                "source_content_hash",
                "feedback_weight",
                "metadata",
                "chunk_index",
                "belongs_to_set",
                "importance_weight",
            ] {
                assert_eq!(rust[key], py[key], "{collection}.{key}");
            }
        }

        let row = |collection: &str, id: Uuid| {
            let (data_type, field) = collection.split_once('_').unwrap();
            mock.get_payload(data_type, field, id).unwrap()
        };
        let chunk_row = row("DocumentChunk_text", chunk.base.id);
        assert_eq!(chunk_row["text"], json!("Alice works at Acme."));
        assert_eq!(chunk_row["document_id"], json!(doc_id.to_string()));
        assert_eq!(chunk_row["document_name"], json!("test.txt"));
        assert_eq!(
            row("EdgeType_relationship_name", edge_type.base.id)["text"],
            json!("works_at")
        );
        assert_eq!(
            row("TextSummary_text", summary.base.id)["source_chunk_id"],
            json!(chunk.base.id.to_string())
        );
        let document_row = row("TextDocument_name", doc_id);
        assert_eq!(document_row["text"], json!("test.txt"));
        assert_eq!(
            document_row["external_metadata"],
            json!(r#"{"source": "fixture"}"#)
        );
    }

    /// The dynamic (custom graph model) site writes the same row: the model's
    /// own properties are not merged in, and a reference scalar it declares is
    /// copied as Python's `getattr` would.
    #[tokio::test]
    async fn dynamic_model_rows_are_index_schema_rows() {
        use cognee_embedding::MockEmbeddingEngine;
        use cognee_vector::MockVectorDB;

        let engine: Arc<dyn EmbeddingEngine> = Arc::new(MockEmbeddingEngine::new(8));
        let mock = Arc::new(MockVectorDB::new());
        let vector: Arc<dyn VectorDB> = mock.clone();

        let doc_id = Uuid::new_v4();
        let mut base = DataPoint::new("Person", None);
        base.source_task = Some("extract_graph_from_data".into());
        let mut properties = serde_json::Map::new();
        properties.insert("name".into(), json!("Alice"));
        properties.insert("age".into(), json!(42));
        properties.insert("document_id".into(), json!(doc_id.to_string()));
        let node = DynamicDataPoint {
            occurrence_id: Uuid::new_v4(),
            base,
            properties,
            property_strs: BTreeMap::new(),
            index_fields: vec!["name".into()],
            transparent: false,
        };
        let dataset_id = Uuid::new_v4();
        let mut stats = IndexedFieldsStats::default();
        index_dynamic_graph_points(
            &[&node],
            dataset_id,
            &engine,
            &vector,
            &CognifyConfig::default(),
            &mut stats,
        )
        .await
        .unwrap();

        let row = mock.get_payload("Person", "name", node.base.id).unwrap();
        let mut keys: Vec<&str> = row.keys().map(String::as_str).collect();
        keys.sort_unstable();
        let mut expected: Vec<&str> = cognee_models::INDEX_SCHEMA_KEYS
            .iter()
            .chain(cognee_models::RUST_ONLY_PAYLOAD_KEYS)
            .copied()
            .collect();
        expected.sort_unstable();
        assert_eq!(keys, expected);
        assert_eq!(row["text"], json!("Alice"));
        assert_eq!(row["type"], json!("IndexSchema"));
        assert_eq!(row["source_task"], serde_json::Value::Null);
        assert_eq!(row["document_id"], json!(doc_id.to_string()));
        assert!(!row.contains_key("age"));
    }

    // Prints a before/after embedding-work comparison for a realistic fixture.
    // The "before" run passes an empty precomputed slice, which reproduces the
    // pre-fix double pass (index_data_points re-embeds everything); the "after"
    // run passes the precomputed vectors so chunks/entities/summaries are
    // embedded once. Run with:
    //   cargo test -p cognee-cognify --lib report_embedding_reuse_savings -- --nocapture
    #[tokio::test]
    async fn report_embedding_reuse_savings() {
        use cognee_embedding::MockEmbeddingEngine;
        use cognee_vector::MockVectorDB;

        let doc_id = Uuid::new_v4();
        let chunks: Vec<DocumentChunk> = (0..24)
            .map(|i| test_chunk(Uuid::new_v4(), doc_id, &format!("chunk text number {i}")))
            .collect();
        let type_ids: Vec<Uuid> = (0..4).map(|_| Uuid::new_v4()).collect();
        let entities: Vec<GraphNodePair> = (0..16)
            .map(|i| test_entity(&format!("Entity {i}"), type_ids[i % 4]))
            .collect();
        let summaries: Vec<TextSummary> = (0..10)
            .map(|i| {
                TextSummary::new(
                    Uuid::new_v4(),
                    format!("summary number {i}"),
                    None,
                    "mock-model".to_string(),
                )
            })
            .collect();

        let overlap = chunks.len() + entities.len() + summaries.len();
        let dataset_id = Uuid::new_v4();

        // Runs generate_embeddings + index_data_points on one counting engine
        // and returns (embed calls, texts embedded). `reuse = false` passes an
        // empty precomputed slice to reproduce the pre-fix behavior.
        async fn measure(
            reuse: bool,
            chunks: &[DocumentChunk],
            entities: &[GraphNodePair],
            summaries: &[TextSummary],
            dataset_id: Uuid,
        ) -> (usize, usize) {
            let engine = Arc::new(MockEmbeddingEngine::new(8));
            let engine_dyn: Arc<dyn EmbeddingEngine> = engine.clone();
            let vector: Arc<dyn VectorDB> = Arc::new(MockVectorDB::new());

            let embeddings = generate_embeddings(chunks, entities, summaries, engine_dyn.clone())
                .await
                .unwrap();
            let precomputed: &[Embedding] = if reuse { &embeddings } else { &[] };
            index_data_points(
                chunks,
                entities,
                summaries,
                &[],
                &[],
                dataset_id,
                engine_dyn,
                vector,
                precomputed,
            )
            .await
            .unwrap();
            (engine.call_count(), engine.embedded_text_count())
        }

        let (before_calls, before_texts) =
            measure(false, &chunks, &entities, &summaries, dataset_id).await;
        let (after_calls, after_texts) =
            measure(true, &chunks, &entities, &summaries, dataset_id).await;

        println!(
            "\n  Embedding work per cognify ({} chunks / {} entities / {} summaries):",
            chunks.len(),
            entities.len(),
            summaries.len()
        );
        println!("    BEFORE (double pass): {before_calls} embed() calls, {before_texts} texts");
        println!("    AFTER  (reuse)      : {after_calls} embed() calls, {after_texts} texts");
        println!(
            "    Saved: {} texts ({:.0}% fewer)\n",
            before_texts - after_texts,
            100.0 * (before_texts - after_texts) as f64 / before_texts as f64,
        );

        // The fix removes exactly one redundant embedding of every
        // chunk/entity/summary text.
        assert_eq!(before_texts - after_texts, overlap);
    }

    /// An in-memory relational database with `dataset_id` already registered.
    ///
    /// Every ownership row carries an FK to `datasets`, and the ledger is now
    /// always written, so a stage under test needs the dataset row to exist —
    /// which every real path (`add` → `cognify`) guarantees.
    async fn ledger_db(dataset_id: Uuid) -> cognee_database::DatabaseConnection {
        use cognee_database::{connect, initialize};

        let db = connect("sqlite::memory:").await.expect("connect");
        initialize(&db).await.expect("migrate");
        seed_dataset(&db, dataset_id).await;
        db
    }

    /// Register `dataset_id` in an existing database, for the same reason.
    async fn seed_dataset(db: &cognee_database::DatabaseConnection, dataset_id: Uuid) {
        use cognee_database::ops::datasets::create_dataset;
        use cognee_models::Dataset;

        create_dataset(
            db,
            Dataset::new("ledger-test".into(), Uuid::new_v4(), None, dataset_id),
        )
        .await
        .expect("seed dataset");
    }

    fn url_metadata(source_uri: &str) -> String {
        json!({"_cognee": {"source_uri": source_uri}}).to_string()
    }

    /// SDK-1694: the task wrappers' provenance stamp reaches every type of an
    /// entity, not only the first.
    #[test]
    fn stamp_entity_provenance_stamps_every_type() {
        let company = EntityType::from_node_type("company", None);
        let fruit = EntityType::from_node_type("fruit", None);
        let mut pair = GraphNodePair::new(
            Entity::new("apple", Some(company.base.id), "", None),
            Some(company),
        );
        pair.extra_entity_types.push(fruit);
        let mut entities = vec![pair];

        stamp_entity_provenance(&mut entities, ADD_DATA_POINTS_TASK_NAME, Some("user"));

        for entity_type in entities[0].entity_types() {
            assert_eq!(
                entity_type.base.source_task.as_deref(),
                Some(ADD_DATA_POINTS_TASK_NAME),
                "{}",
                entity_type.name
            );
            assert_eq!(entity_type.base.source_user.as_deref(), Some("user"));
            // Python's extraction stamp writes no rank (SDK-1828 N7).
            assert_eq!(entity_type.base.topological_rank, Some(0));
        }
    }

    /// SDK-1694: an extracted edge that ends at an entity's second type is
    /// labelled with that type's name, like one ending at the first.
    #[test]
    fn extracted_edge_text_knows_every_type_name() {
        let company = EntityType::from_node_type("company", None);
        let fruit = EntityType::from_node_type("fruit", None);
        let mut pair = GraphNodePair::new(
            Entity::new("apple", Some(company.base.id), "", None),
            Some(company.clone()),
        );
        pair.extra_entity_types.push(fruit.clone());
        let source = Uuid::new_v4();
        let edge = |target: Uuid| {
            let mut edge = GraphEdgePair::new(source, target, "subclass_of");
            edge.add_property("edge_text", "");
            edge
        };
        let mut other = GraphNodePair::new(Entity::new("produce", None, "", None), None);
        other.entity.base.id = source;
        let mut dedup = crate::graph_integration::DeduplicationResult {
            unique_nodes: vec![pair, other],
            unique_edges: vec![edge(company.base.id), edge(fruit.base.id)],
        };

        stamp_extracted_edge_text(&mut dedup, &[]);

        for (edge, name) in dedup.unique_edges.iter().zip(["company", "fruit"]) {
            let text = edge
                .properties
                .get("edge_text")
                .cloned()
                .unwrap_or_default();
            assert!(text.contains(name), "{text:?}");
        }
    }

    /// SDK-1694: an entity with two types keeps both through
    /// `add_data_points` — both EntityType nodes and `is_a` edges in the
    /// graph, both types indexed, both in the ledger, and the second type's
    /// `is_a` edge labelled like the first's.
    #[tokio::test]
    async fn add_data_points_persists_every_type_of_an_entity() {
        use cognee_database::ops::graph_storage::{get_edges_by_dataset, get_nodes_by_dataset};
        use cognee_embedding::MockEmbeddingEngine;
        use cognee_vector::MockVectorDB;

        let dataset_id = Uuid::new_v4();
        let document_id = Uuid::new_v4();
        let chunk_id = Uuid::new_v4();
        let company = EntityType::from_node_type("company", Some(dataset_id));
        let fruit = EntityType::from_node_type("fruit", Some(dataset_id));
        let mut apple = Entity::new("apple", Some(company.base.id), "", Some(dataset_id));
        apple.extra_types.push(fruit.base.id);
        let apple_id = apple.base.id;
        let mut pair = GraphNodePair::new(apple, Some(company.clone()));
        pair.extra_entity_types.push(fruit.clone());

        let mut producers = ArtifactProducers::default();
        producers.record_entity(apple_id, chunk_id);
        let mut chunk = test_chunk(chunk_id, document_id, "Apple is a company and a fruit.");
        chunk.contains = vec![json!(apple_id.to_string())];
        let input = SummarizedData {
            chunks: vec![chunk],
            documents: vec![test_document_with_metadata(document_id, None)],
            entities: vec![pair],
            timestamps: vec![],
            edges: vec![],
            claimed_existing_edges: vec![],
            handoff: PersistHandoff::default(),
            producers,
            dynamic_graphs: vec![],
            summaries: vec![],
            dataset_id,
            user_id: Some(Uuid::new_v4()),
            tenant_id: None,
            failures: FailureReport::default(),
        };
        let graph_db = Arc::new(cognee_graph::MockGraphDB::new());
        let vector_db = Arc::new(MockVectorDB::new());
        let db = ledger_db(dataset_id).await;

        add_data_points(
            &input,
            graph_db.clone(),
            vector_db.clone(),
            Arc::new(MockEmbeddingEngine::new(8)),
            &db,
            Some(Uuid::new_v4()),
            &CognifyConfig::default(),
        )
        .await
        .expect("the entity persists");

        let (_, graph_edges) = graph_db.get_graph_data().await.expect("graph data");
        for entity_type in [&company, &fruit] {
            let id = entity_type.base.id;
            assert!(
                graph_db.has_node(&id.to_string()).await.expect("lookup"),
                "{} is a graph node",
                entity_type.name
            );
            let is_a = graph_edges
                .iter()
                .find(|edge| {
                    edge.0 == apple_id.to_string() && edge.1 == id.to_string() && edge.2 == "is_a"
                })
                .unwrap_or_else(|| panic!("apple is_a {}", entity_type.name));
            // The edge-text pass knows the type's name, so the edge reads as
            // a sentence about it rather than about a bare id.
            let text = is_a
                .3
                .get("edge_text")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default();
            assert!(text.contains(&entity_type.name), "{text:?}");
            assert!(
                vector_db.get_payload("EntityType", "name", id).is_some(),
                "{} is indexed",
                entity_type.name
            );
        }

        let ledger_nodes = get_nodes_by_dataset(&db, dataset_id).await.expect("nodes");
        for entity_type in [&company, &fruit] {
            assert!(
                ledger_nodes
                    .iter()
                    .any(|row| row.slug == entity_type.base.id),
                "{} has a ledger row",
                entity_type.name
            );
        }
        let is_a_rows = get_edges_by_dataset(&db, dataset_id)
            .await
            .expect("edges")
            .into_iter()
            .filter(|row| row.relationship_name == "is_a")
            .count();
        assert_eq!(is_a_rows, 2, "one ledger row per is_a edge");
    }

    #[tokio::test]
    async fn add_data_points_stores_indexes_and_links_dynamic_graphs() {
        use cognee_database::ops::graph_storage::get_edges_by_dataset;
        use cognee_embedding::MockEmbeddingEngine;
        use cognee_vector::MockVectorDB;

        let dataset_id = Uuid::new_v4();
        let document_id = Uuid::new_v4();
        let chunk_id = Uuid::new_v4();
        let schema = DynamicGraphSchema::compile(&json!({
            "$defs": {
                "Person": {
                    "title": "Person",
                    "type": "object",
                    "properties": {
                        "name": {"type": "string"},
                        "metadata": {"type": "object", "default": {
                            "index_fields": ["name"], "identity_fields": ["name"]
                        }}
                    },
                    "required": ["name"]
                }
            },
            "title": "Company",
            "type": "object",
            "properties": {
                "name": {"type": "string"},
                "employees": {"type": "array", "items": {"$ref": "#/$defs/Person"}},
                "metadata": {"type": "object", "default": {
                    "index_fields": ["name"], "identity_fields": ["name"]
                }}
            },
            "required": ["name", "employees"]
        }))
        .expect("schema compiles");
        let graph = schema
            .materialize(
                &json!({"name": "Acme", "employees": [{"name": "Alice"}]}),
                dataset_id,
            )
            .expect("answer materializes");
        let company_id = graph.root;
        let person_id = Uuid::new_v5(&Uuid::NAMESPACE_OID, b"Person:alice");
        let mut chunk = test_chunk(chunk_id, document_id, "Alice works at Acme");
        chunk.contains = vec![json!(company_id.to_string())];
        let input = SummarizedData {
            chunks: vec![chunk],
            documents: vec![test_document_with_metadata(document_id, None)],
            entities: vec![],
            timestamps: vec![],
            edges: vec![],
            claimed_existing_edges: vec![],
            handoff: PersistHandoff::default(),
            producers: ArtifactProducers::default(),
            dynamic_graphs: vec![AttributedDynamicGraph {
                graph,
                chunk_id,
                data_id: document_id,
            }],
            summaries: vec![],
            dataset_id,
            user_id: Some(Uuid::new_v4()),
            tenant_id: None,
            failures: FailureReport::default(),
        };
        let graph_db = Arc::new(cognee_graph::MockGraphDB::new());
        let vector_db = Arc::new(MockVectorDB::new());
        let db = ledger_db(dataset_id).await;

        let result = add_data_points(
            &input,
            graph_db.clone(),
            vector_db.clone(),
            Arc::new(MockEmbeddingEngine::new(8)),
            &db,
            Some(Uuid::new_v4()),
            &CognifyConfig {
                retain_embeddings: true,
                ..CognifyConfig::default()
            },
        )
        .await
        .expect("dynamic graph persists");

        assert!(
            graph_db
                .has_node(&company_id.to_string())
                .await
                .expect("company lookup")
        );
        assert!(
            graph_db
                .has_node(&person_id.to_string())
                .await
                .expect("person lookup")
        );
        assert!(
            graph_db.edge_count() >= 3,
            "is_part_of, contains and employees"
        );
        assert!(
            vector_db
                .get_payload("Company", "name", company_id)
                .is_some()
        );
        let person_payload = vector_db
            .get_payload("Person", "name", person_id)
            .expect("person vector payload");
        assert_eq!(person_payload.get("text"), Some(&json!("Alice")));
        assert_eq!(result.indexed_fields.get("Company", "name"), 1);
        assert_eq!(result.indexed_fields.get("Person", "name"), 1);
        assert_eq!(result.embedding_count, result.embeddings.len());
        assert_eq!(result.embedding_count, 3, "chunk plus two dynamic fields");
        // Custom endpoints are labelled like Python's `_get_node_label`, so
        // the chunk's `contains` edge and the field edge get its sentence.
        let contains_text = "Alice works at Acme contains Acme.";
        let employees_text = "Acme employees Alice.";
        let (_, graph_edges) = graph_db.get_graph_data().await.expect("graph data");
        let graph_edge_text = |relationship: &str, target: Uuid| {
            graph_edges
                .iter()
                .find(|edge| edge.2 == relationship && edge.1 == target.to_string())
                .and_then(|edge| edge.3.get("edge_text"))
                .and_then(serde_json::Value::as_str)
                .map(str::to_string)
        };
        assert_eq!(
            graph_edge_text("contains", company_id).as_deref(),
            Some(contains_text)
        );
        assert_eq!(
            graph_edge_text("employees", person_id).as_deref(),
            Some(employees_text)
        );
        for text in [contains_text, employees_text] {
            assert!(
                result
                    .edge_types
                    .iter()
                    .any(|edge_type| edge_type.base.id == EdgeType::deterministic_id(text)),
                "EdgeType keyed on {text:?}"
            );
        }
        assert!(
            !result
                .edge_types
                .iter()
                .any(|edge_type| edge_type.base.id == EdgeType::deterministic_id("employees"))
        );

        // The attributed ledger row for the chunk's `contains` edge is keyed
        // on the same text as the structural one.
        let ledger_edges = get_edges_by_dataset(&db, dataset_id).await.expect("ledger");
        assert!(ledger_edges.iter().any(|row| {
            row.data_id == document_id
                && row.relationship_name == contains_text
                && row.label.as_deref() == Some("contains")
        }));

        // Python no longer writes `Triplet_text` (SDK-1115): no triplet
        // collection, whatever the graph holds.
        assert!(
            !vector_db
                .has_collection("Triplet", "text")
                .await
                .expect("collection lookup"),
            "cognify must not write a Triplet collection"
        );
    }

    #[tokio::test]
    async fn add_data_points_skips_null_dynamic_index_fields() {
        use cognee_embedding::MockEmbeddingEngine;
        use cognee_vector::MockVectorDB;

        let dataset_id = Uuid::new_v4();
        let document_id = Uuid::new_v4();
        let chunk_id = Uuid::new_v4();
        let graph = DynamicGraphSchema::compile(&json!({
            "title": "Note",
            "type": "object",
            "properties": {
                "title": {"type": "string"},
                "summary": {"anyOf": [{"type": "string"}, {"type": "null"}], "default": null},
                "metadata": {"type": "object", "default": {
                    "index_fields": ["title", "summary"], "identity_fields": ["title"]
                }}
            },
            "required": ["title"]
        }))
        .expect("schema compiles")
        .materialize(&json!({"title": "Plan", "summary": null}), dataset_id)
        .expect("answer materializes");
        let mut chunk = test_chunk(chunk_id, document_id, "The plan");
        chunk.contains = vec![json!(graph.root.to_string())];
        let input = SummarizedData {
            chunks: vec![chunk],
            documents: vec![test_document_with_metadata(document_id, None)],
            entities: vec![],
            timestamps: vec![],
            edges: vec![],
            claimed_existing_edges: vec![],
            handoff: PersistHandoff::default(),
            producers: ArtifactProducers::default(),
            dynamic_graphs: vec![AttributedDynamicGraph {
                graph,
                chunk_id,
                data_id: document_id,
            }],
            summaries: vec![],
            dataset_id,
            user_id: None,
            tenant_id: None,
            failures: FailureReport::default(),
        };
        let vector_db = Arc::new(MockVectorDB::new());
        let db = ledger_db(dataset_id).await;

        let result = add_data_points(
            &input,
            Arc::new(cognee_graph::MockGraphDB::new()),
            vector_db.clone(),
            Arc::new(MockEmbeddingEngine::new(8)),
            &db,
            None,
            &CognifyConfig::default(),
        )
        .await
        .expect("dynamic graph persists");

        assert_eq!(result.indexed_fields.get("Note", "title"), 1);
        assert_eq!(result.indexed_fields.get("Note", "summary"), 0);
        assert!(
            !vector_db
                .has_collection("Note", "summary")
                .await
                .expect("collection lookup")
        );
        assert_eq!(result.embedding_count, 2, "chunk plus the non-null title");
    }

    #[test]
    fn attach_dynamic_graphs_keeps_only_complete_files_after_an_abort() {
        let dataset_id = Uuid::new_v4();
        let schema = DynamicGraphSchema::compile(&json!({
            "title": "Topic", "type": "object",
            "properties": {"name": {"type": "string"}},
            "required": ["name"]
        }))
        .expect("schema compiles");
        let (kept_doc, failed_doc) = (Uuid::new_v4(), Uuid::new_v4());
        let kept_chunk = test_chunk(Uuid::new_v4(), kept_doc, "kept");
        let failed_sibling =
            test_chunk(Uuid::new_v4(), failed_doc, "extracted, but its file failed");
        let input = ExtractedChunks {
            chunks: vec![kept_chunk.clone(), failed_sibling],
            documents: vec![
                test_document_with_metadata(kept_doc, None),
                test_document_with_metadata(failed_doc, None),
            ],
            dataset_id,
            user_id: None,
            tenant_id: None,
            failures: FailureReport::default(),
        };
        let graph = schema
            .materialize(&json!({"name": "kept"}), dataset_id)
            .expect("answer materializes");
        let root = graph.root;
        let extracted = DynamicExtractionData {
            graphs: vec![AttributedDynamicGraph {
                graph,
                chunk_id: kept_chunk.base.id,
                data_id: kept_doc,
            }],
            failures: FailureReport::default(),
            excluded_items: HashSet::from([failed_doc]),
        };

        let data = attach_dynamic_graphs(&input, extracted, None);

        assert_eq!(data.chunks.len(), 1);
        assert_eq!(data.chunks[0].base.id, kept_chunk.base.id);
        assert_eq!(data.chunks[0].contains, vec![json!(root.to_string())]);
        let documents: Vec<Uuid> = data.documents.iter().map(|d| d.base.id).collect();
        assert_eq!(documents, [kept_doc]);
    }

    #[test]
    fn dynamic_storage_shares_claims_within_one_data_item_batch_only() {
        // Python's `add_data_points` runs per data item and per
        // `chunks_per_batch` chunks, sharing node claims inside that call.
        let schema = DynamicGraphSchema::compile(&json!({
            "$defs": {"Company": {
                "title": "Company", "type": "object",
                "properties": {
                    "name": {"type": "string"},
                    "metadata": {"type": "object", "default": {"identity_fields": ["name"]}}
                },
                "required": ["name"]
            }},
            "title": "Person", "type": "object",
            "properties": {
                "name": {"type": "string"},
                "employer": {"$ref": "#/$defs/Company"},
                "metadata": {"type": "object", "default": {"identity_fields": ["name"]}}
            },
            "required": ["name", "employer"]
        }))
        .expect("schema compiles");
        let (doc_a, doc_b) = (Uuid::new_v4(), Uuid::new_v4());
        let chunks = vec![
            test_chunk(Uuid::new_v4(), doc_a, "Alice works at Acme"),
            test_chunk(Uuid::new_v4(), doc_a, "Alice works at Initech"),
            test_chunk(Uuid::new_v4(), doc_b, "Alice works at Initech"),
            test_chunk(Uuid::new_v4(), doc_a, "Alice works at Globex"),
        ];
        let graphs: Vec<AttributedDynamicGraph> = chunks
            .iter()
            .zip(["Acme", "Initech", "Initech", "Globex"])
            .map(|(chunk, employer)| AttributedDynamicGraph {
                graph: schema
                    .materialize(
                        &json!({"name": "Alice", "employer": {"name": employer}}),
                        Uuid::nil(),
                    )
                    .expect("answer materializes"),
                chunk_id: chunk.base.id,
                data_id: chunk.document_id,
            })
            .collect();
        let edge_count = |stored: &StoredDynamicGraph| stored.relationships.len();

        // Two chunks per batch: doc A's third chunk opens a new batch.
        let config = CognifyConfig {
            chunks_per_batch: 2,
            ..CognifyConfig::default()
        };
        let stored = store_dynamic_graphs(&graphs, &chunks, &config);
        let counts: Vec<(usize, usize)> = stored
            .iter()
            .map(|stored| (stored.nodes.len(), edge_count(stored)))
            .collect();
        // Doc A chunk 2 loses to chunk 1's Alice; doc B and doc A's next
        // batch claim afresh.
        assert_eq!(counts, [(2, 1), (0, 0), (2, 1), (2, 1)]);

        let config = CognifyConfig {
            chunks_per_batch: 10,
            ..CognifyConfig::default()
        };
        let counts: Vec<(usize, usize)> = store_dynamic_graphs(&graphs, &chunks, &config)
            .iter()
            .map(|stored| (stored.nodes.len(), edge_count(stored)))
            .collect();
        assert_eq!(counts, [(2, 1), (0, 0), (2, 1), (0, 0)]);
    }

    #[tokio::test]
    async fn dynamic_extraction_consumes_configured_graph_schema() {
        let dataset_id = Uuid::new_v4();
        let document_id = Uuid::new_v4();
        let chunk = test_chunk(Uuid::new_v4(), document_id, "Acme employs Alice");
        let input = ExtractedChunks {
            chunks: vec![chunk.clone()],
            documents: vec![test_document_with_metadata(document_id, None)],
            dataset_id,
            user_id: None,
            tenant_id: None,
            failures: FailureReport::default(),
        };
        let schema = json!({
            "$defs": {
                "Person": {
                    "title": "Person",
                    "type": "object",
                    "properties": {
                        "name": {"type": "string"},
                        "metadata": {"type": "object", "default": {
                            "index_fields": ["name"], "identity_fields": ["name"]
                        }}
                    },
                    "required": ["name"]
                }
            },
            "title": "Company",
            "type": "object",
            "properties": {
                "name": {"type": "string"},
                "employees": {"type": "array", "items": {"$ref": "#/$defs/Person"}},
                "metadata": {"type": "object", "default": {
                    "index_fields": ["name"], "identity_fields": ["name"]
                }}
            },
            "required": ["name", "employees"]
        });
        let config = CognifyConfig::default().with_graph_schema(schema);
        let llm: Arc<dyn Llm> = Arc::new(cognee_test_utils::MockLlm::new(vec![
            json!({"name": "Acme", "employees": [{"name": "Alice"}]}).to_string(),
        ]));

        let extracted = extract_dynamic_graphs_from_data(&input, llm, &config)
            .await
            .expect("runtime extraction succeeds");

        assert!(extracted.failures.is_empty());
        assert_eq!(extracted.graphs.len(), 1);
        assert_eq!(extracted.graphs[0].chunk_id, chunk.base.id);
        assert_eq!(extracted.graphs[0].graph.nodes.len(), 2);
        assert_eq!(extracted.graphs[0].graph.relationships.len(), 1);
    }

    #[tokio::test]
    async fn add_data_points_stores_document_node_and_indexes_document_name() {
        use cognee_embedding::MockEmbeddingEngine;
        use cognee_vector::MockVectorDB;

        let graph: Arc<dyn GraphDBTrait> = Arc::new(cognee_graph::MockGraphDB::new());
        let vector: Arc<dyn VectorDB> = Arc::new(MockVectorDB::new());
        let engine: Arc<dyn EmbeddingEngine> = Arc::new(MockEmbeddingEngine::new(8));

        let doc_id = Uuid::parse_str("00000000-0000-0000-0000-0000000000a1").unwrap();
        let chunk_id = Uuid::parse_str("00000000-0000-0000-0000-0000000000b1").unwrap();
        let document = test_document_with_metadata(doc_id, None);
        let chunk = test_chunk(chunk_id, doc_id, "Hello world");

        let dataset_id = Uuid::new_v4();
        let db = ledger_db(dataset_id).await;

        let input = SummarizedData {
            chunks: vec![chunk],
            documents: vec![document],
            entities: vec![],
            timestamps: vec![],
            edges: vec![],
            claimed_existing_edges: vec![],
            handoff: PersistHandoff::default(),
            producers: ArtifactProducers::default(),
            dynamic_graphs: vec![],
            summaries: vec![],
            dataset_id,
            user_id: None,
            tenant_id: None,
            failures: FailureReport::default(),
        };

        let config = CognifyConfig::default();
        add_data_points(
            &input,
            Arc::clone(&graph),
            Arc::clone(&vector),
            Arc::clone(&engine),
            &db,
            None,
            &config,
        )
        .await
        .unwrap();

        // (a) Document stored as a graph node with id == data id and the
        //     concrete subclass type.
        let node = graph
            .get_node(&doc_id.to_string())
            .await
            .unwrap()
            .expect("document node should exist");
        assert_eq!(
            node.get("type").and_then(|v| v.as_str()),
            Some("TextDocument")
        );

        // (b) A TextDocument_name collection exists with exactly one point.
        assert!(vector.has_collection("TextDocument", "name").await.unwrap());
        assert_eq!(
            vector
                .collection_size("TextDocument", "name")
                .await
                .unwrap(),
            1
        );
    }

    /// SDK-1037 P4: a storage run records which chunk supports which graph
    /// edge (`provenance_edge_evidence`), a lookup resolves those rows to the
    /// supporting chunk, and deleting the data row sweeps them.
    #[tokio::test]
    async fn add_data_points_captures_edge_evidence_for_the_lookup() {
        use cognee_database::DeleteDb;
        use cognee_database::ops::data::create_data;
        use cognee_database::ops::edge_evidence::get_edge_evidence_records;
        use cognee_embedding::MockEmbeddingEngine;
        use cognee_utils::id_generation::generate_edge_object_id;
        use cognee_vector::MockVectorDB;

        let dataset_id = Uuid::new_v4();
        let user_id = Uuid::new_v4();
        let document_id = Uuid::new_v4();
        let run_id = Uuid::new_v4();
        let db = ledger_db(dataset_id).await;
        create_data(
            &db,
            cognee_models::Data::builder(
                document_id,
                "report.txt",
                "file:///tmp/report.txt",
                "file:///tmp/report.txt",
                "txt",
                "text/plain",
                "hash",
                user_id,
            )
            .dataset_id(dataset_id)
            .build(),
        )
        .await
        .expect("seed data row");

        let chunk_id = Uuid::new_v4();
        let other_chunk_id = Uuid::new_v4();
        let type_id = Uuid::new_v4();
        let (alice, bob) = (test_entity("Alice", type_id), test_entity("Bob", type_id));
        let edge = GraphEdgePair::new(alice.entity.base.id, bob.entity.base.id, "works_with");
        // The merged edge was produced by both chunks of the document.
        let mut producers = ArtifactProducers::default();
        producers.record_edge(edge.dedup_key(), chunk_id);
        producers.record_edge(edge.dedup_key(), other_chunk_id);
        let mut other_chunk = test_chunk(other_chunk_id, document_id, "Bob works with Alice");
        other_chunk.chunk_index = 1;
        let input = SummarizedData {
            chunks: vec![
                test_chunk(chunk_id, document_id, "Alice works with Bob"),
                other_chunk,
            ],
            documents: vec![test_document_with_metadata(document_id, None)],
            entities: vec![alice.clone(), bob.clone()],
            timestamps: vec![],
            edges: vec![edge],
            claimed_existing_edges: vec![],
            handoff: PersistHandoff::default(),
            producers,
            dynamic_graphs: vec![],
            summaries: vec![],
            dataset_id,
            user_id: Some(user_id),
            tenant_id: None,
            failures: FailureReport::default(),
        };
        let run = |config: CognifyConfig| {
            let input = &input;
            let db = &db;
            async move {
                add_data_points(
                    input,
                    Arc::new(cognee_graph::MockGraphDB::new()),
                    Arc::new(MockVectorDB::new()),
                    Arc::new(MockEmbeddingEngine::new(8)),
                    db,
                    Some(run_id),
                    &config,
                )
                .await
                .expect("storage succeeds");
            }
        };

        async fn ledger_rows(db: &cognee_database::DatabaseConnection) -> u64 {
            use sea_orm::{EntityTrait, PaginatorTrait};
            cognee_database::entities::provenance_edge_evidence::Entity::find()
                .count(db)
                .await
                .expect("count ledger rows")
        }

        // No user: nothing is captured, as Python's buffer skips a context
        // without one (the ownership ledger still falls back to the default
        // user).
        let userless = SummarizedData {
            user_id: None,
            ..input.clone()
        };
        add_data_points(
            &userless,
            Arc::new(cognee_graph::MockGraphDB::new()),
            Arc::new(MockVectorDB::new()),
            Arc::new(MockEmbeddingEngine::new(8)),
            &db,
            Some(run_id),
            &CognifyConfig::default(),
        )
        .await
        .expect("storage succeeds");
        assert_eq!(ledger_rows(&db).await, 0);

        // Off: nothing is captured.
        run(CognifyConfig::default().with_edge_evidence(false)).await;
        assert_eq!(ledger_rows(&db).await, 0);
        let edge_id = generate_edge_object_id(
            &alice.entity.base.id.to_string(),
            &bob.entity.base.id.to_string(),
            "works_with",
        );
        let supports = |db| async move {
            get_edge_evidence_records(db, dataset_id, &[edge_id], 5, 50)
                .await
                .expect("lookup")
        };
        assert!(supports(&db).await.is_empty());

        // On: the run id has no `COMPLETED` pipeline_runs row yet, so the
        // supports are not active until the run completes.
        run(CognifyConfig::default()).await;
        assert!(
            supports(&db).await.is_empty(),
            "an unfinished run is ignored"
        );
        cognee_database::ops::pipeline_runs::create_pipeline_run(
            &db,
            cognee_database::PipelineRun {
                id: Uuid::new_v4(),
                created_at: Utc::now(),
                status: cognee_database::PipelineRunStatus::Completed,
                pipeline_run_id: run_id,
                pipeline_name: "cognify_pipeline".to_string(),
                pipeline_id: Uuid::new_v4(),
                dataset_id: Some(dataset_id),
                run_info: None,
                user_id: None,
            },
        )
        .await
        .expect("complete the run");

        let found = supports(&db).await;
        let mut chunks: Vec<_> = found.iter().map(|r| (r.chunk_index, r.chunk_id)).collect();
        chunks.sort();
        assert_eq!(chunks, vec![(Some(0), chunk_id), (Some(1), other_chunk_id)]);
        assert!(found.iter().all(|record| {
            record.data_id == document_id && record.document_name.as_deref() == Some("report.txt")
        }));

        // Storing again under the same run changes nothing (deterministic ids).
        run(CognifyConfig::default()).await;
        assert_eq!(supports(&db).await.len(), 2);

        // The chunk's own `is_part_of` edge is structural evidence too.
        let document_edge = generate_edge_object_id(
            &chunk_id.to_string(),
            &document_id.to_string(),
            "is_part_of",
        );
        let structural = get_edge_evidence_records(&db, dataset_id, &[document_edge], 5, 50)
            .await
            .expect("structural lookup");
        assert_eq!(structural.len(), 1);
        assert_eq!(structural[0].chunk_id, chunk_id);

        // Deleting the data row sweeps its evidence.
        DeleteDb::delete_data(&db, document_id)
            .await
            .expect("delete data row");
        assert!(supports(&db).await.is_empty());
        assert!(
            get_edge_evidence_records(&db, dataset_id, &[document_edge], 5, 50)
                .await
                .expect("lookup after delete")
                .is_empty()
        );
    }

    /// SDK-711: a run keeps its chunk/entity/summary vectors only when asked
    /// to. Not keeping them must change nothing else — same count reported,
    /// same points indexed, same embedding work done.
    #[tokio::test]
    async fn add_data_points_keeps_vectors_only_on_request() {
        use cognee_embedding::MockEmbeddingEngine;
        use cognee_vector::MockVectorDB;

        let doc_id = Uuid::new_v4();
        let chunks = vec![
            test_chunk(Uuid::new_v4(), doc_id, "first chunk"),
            test_chunk(Uuid::new_v4(), doc_id, "second chunk"),
        ];
        let shared_type = Uuid::new_v4();
        let entities = vec![
            test_entity("Alice", shared_type),
            test_entity("Bob", shared_type),
        ];
        let summaries = vec![TextSummary::new(
            chunks[0].base.id,
            "a summary".to_string(),
            None,
            "mock-model".to_string(),
        )];
        let dataset_id = Uuid::new_v4();
        let input = SummarizedData {
            chunks: chunks.clone(),
            documents: vec![],
            entities,
            timestamps: vec![],
            edges: vec![],
            claimed_existing_edges: vec![],
            handoff: PersistHandoff::default(),
            producers: ArtifactProducers::default(),
            dynamic_graphs: vec![],
            summaries,
            dataset_id,
            user_id: None,
            tenant_id: None,
            failures: FailureReport::default(),
        };

        let run = |retain: bool| {
            let input = &input;
            async move {
                let engine = Arc::new(MockEmbeddingEngine::new(8));
                let vector = Arc::new(MockVectorDB::new());
                let db = ledger_db(dataset_id).await;
                let result = add_data_points(
                    input,
                    Arc::new(cognee_graph::MockGraphDB::new()),
                    vector.clone(),
                    engine.clone(),
                    &db,
                    None,
                    &CognifyConfig::default().with_retained_embeddings(retain),
                )
                .await
                .unwrap();
                (result, vector, engine.embedded_text_count())
            }
        };

        let (dropped, dropped_store, dropped_work) = run(false).await;
        let (kept, kept_store, kept_work) = run(true).await;

        assert!(
            dropped.embeddings.is_empty(),
            "vectors are not kept by default"
        );
        assert_eq!(
            dropped.embedding_count, 5,
            "2 chunks + 2 entities + 1 summary"
        );
        assert_eq!(kept.embeddings.len(), 5);
        assert_eq!(kept.embedding_count, 5);
        assert_eq!(
            dropped_work, kept_work,
            "not keeping the vectors must not embed anything twice or skip anything"
        );
        for (data_type, field, size) in [
            ("DocumentChunk", "text", 2),
            ("Entity", "name", 2),
            ("TextSummary", "text", 1),
        ] {
            assert_eq!(
                dropped_store
                    .collection_size(data_type, field)
                    .await
                    .unwrap(),
                size,
                "{data_type}_{field}"
            );
        }
        // The same rows either way, up to their write time.
        let untimed = |payload: Option<HashMap<String, serde_json::Value>>| {
            payload.map(|mut p| {
                p.remove("created_at");
                p.remove("updated_at");
                p
            })
        };
        for chunk in &chunks {
            assert_eq!(
                untimed(dropped_store.get_payload("DocumentChunk", "text", chunk.base.id)),
                untimed(kept_store.get_payload("DocumentChunk", "text", chunk.base.id)),
            );
        }
    }

    #[tokio::test]
    async fn extracted_edge_description_persists_as_edge_text_property() {
        use crate::fact_extraction::{Edge, KnowledgeGraph, Node};
        use cognee_ontology::NoOpOntologyResolver;

        let graph = KnowledgeGraph {
            nodes: vec![
                Node {
                    id: "alice".to_string(),
                    name: "Alice".to_string(),
                    node_type: "PERSON".to_string(),
                    description: "A person".to_string(),
                },
                Node {
                    id: "acme".to_string(),
                    name: "Acme".to_string(),
                    node_type: "ORGANIZATION".to_string(),
                    description: "A company".to_string(),
                },
            ],
            edges: vec![Edge {
                source_node_id: "alice".to_string(),
                target_node_id: "acme".to_string(),
                relationship_name: "founded".to_string(),
                // Leading/trailing whitespace exercises the trim semantics.
                description: Some("  Alice founded Acme  ".to_string()),
            }],
        };

        let chunk_id = Uuid::new_v4();
        let dataset_id = Uuid::new_v4();
        let resolver = NoOpOntologyResolver::new();

        let (_nodes, edges, _claimed_edges, _producers) = expand_with_nodes_and_edges(
            vec![(chunk_id, graph)],
            dataset_id,
            &HashMap::new(),
            &HashMap::new(),
            &HashSet::new(),
            &resolver,
            None,
            None,
        )
        .await;

        assert_eq!(edges.len(), 1);
        let edge_text = edges[0]
            .properties
            .get("edge_text")
            .expect("edge_text property should be set");
        // Trimmed, matching Python _strip_nonblank_text.
        assert_eq!(edge_text, "Alice founded Acme");
    }

    /// An extracted edge with no description leaves the extraction stage with
    /// Python's default sentence as its `edge_text`, not the empty string.
    #[tokio::test]
    async fn an_undescribed_extracted_edge_gets_the_default_sentence() {
        use crate::fact_extraction::{Edge, KnowledgeGraph, Node};
        use cognee_ontology::NoOpOntologyResolver;

        let node = |id: &str, name: &str| Node {
            id: id.to_string(),
            name: name.to_string(),
            node_type: "PERSON".to_string(),
            description: String::new(),
        };
        let graph = KnowledgeGraph {
            nodes: vec![node("alice", "Alice"), node("bob", "Bob")],
            edges: vec![Edge {
                source_node_id: "alice".to_string(),
                target_node_id: "bob".to_string(),
                relationship_name: "is_a_friend_of".to_string(),
                description: None,
            }],
        };

        let (nodes, edges, _claimed_edges, _producers) = expand_with_nodes_and_edges(
            vec![(Uuid::new_v4(), graph)],
            Uuid::new_v4(),
            &HashMap::new(),
            &HashMap::new(),
            &HashSet::new(),
            &NoOpOntologyResolver::new(),
            None,
            None,
        )
        .await;
        let mut dedup_result = deduplicate_nodes_and_edges(nodes, edges);
        stamp_extracted_edge_text(&mut dedup_result, &[]);

        let name_of = |id: Uuid| {
            dedup_result
                .unique_nodes
                .iter()
                .find(|pair| pair.entity.base.id == id)
                .map(|pair| pair.entity.name.clone())
                .expect("endpoint is an extracted entity")
        };
        let edge = &dedup_result.unique_edges[0];
        assert_eq!(
            edge.properties["edge_text"],
            format!(
                "{} is a friend of {}.",
                name_of(edge.source_entity_id),
                name_of(edge.target_entity_id)
            )
        );
    }

    #[test]
    fn cognify_config_creates_web_page_nodes_by_default() {
        assert!(CognifyConfig::default().create_web_page_nodes);
        assert!(
            !CognifyConfig::default()
                .with_web_page_nodes(false)
                .create_web_page_nodes
        );
    }

    #[tokio::test]
    async fn create_web_page_nodes_creates_deterministic_page_site_and_edges() {
        let graph = Arc::new(cognee_graph::MockGraphDB::new());
        let doc_id = Uuid::parse_str("00000000-0000-0000-0000-000000000101").unwrap();
        let chunk_id = Uuid::parse_str("00000000-0000-0000-0000-000000000201").unwrap();
        let final_url = "https://Example.com/path?q=1";
        let documents = vec![test_document_with_metadata(
            doc_id,
            Some(url_metadata(final_url)),
        )];
        let chunks = vec![test_chunk(chunk_id, doc_id, "Visible page content")];

        let dataset_id = Uuid::new_v4();
        let db = ledger_db(dataset_id).await;
        create_web_page_nodes(
            &documents,
            &chunks,
            graph.clone(),
            &db,
            LedgerIdentity::new(None, None, dataset_id, None),
        )
        .await
        .unwrap();

        let page_id = web_page_id("https://example.com/path?q=1").to_string();
        let site_id = web_site_id("example.com").to_string();
        let (nodes, edges) = graph.get_graph_data().await.unwrap();
        assert_eq!(
            nodes.len(),
            3,
            "the WebPage, the WebSite and the sourced chunk"
        );
        let chunk = graph
            .get_node(&chunk_id.to_string())
            .await
            .unwrap()
            .expect("the chunk the SOURCED_FROM edge starts at is written");
        assert_eq!(
            chunk.get("type").and_then(|v| v.as_str()),
            Some("DocumentChunk")
        );

        let page = graph.get_node(&page_id).await.unwrap().unwrap();
        assert_eq!(page.get("type").and_then(|v| v.as_str()), Some("WebPage"));
        assert_eq!(
            page.get("url").and_then(|v| v.as_str()),
            Some("https://example.com/path?q=1")
        );
        assert!(!page.contains_key("title"), "add does not parse the page");
        assert_eq!(
            page.get("content").and_then(|v| v.as_str()),
            Some("Visible page content")
        );
        assert!(
            !page.contains_key("created_at"),
            "WebPage node payload should be deterministic"
        );

        let site = graph.get_node(&site_id).await.unwrap().unwrap();
        assert_eq!(site.get("type").and_then(|v| v.as_str()), Some("WebSite"));
        assert_eq!(
            site.get("domain").and_then(|v| v.as_str()),
            Some("example.com")
        );

        assert_eq!(edges.len(), 2);
        assert!(edges.iter().any(|(source, target, rel, _)| {
            source == &page_id && target == &site_id && rel == "PART_OF"
        }));
        assert!(edges.iter().any(|(source, target, rel, _)| {
            source == &chunk_id.to_string() && target == &page_id && rel == "SOURCED_FROM"
        }));
    }

    #[tokio::test]
    async fn create_web_page_nodes_truncates_content_to_500_chars() {
        let graph = Arc::new(cognee_graph::MockGraphDB::new());
        let doc_id = Uuid::new_v4();
        let long_text = "a".repeat(650);
        let documents = vec![test_document_with_metadata(
            doc_id,
            Some(url_metadata("https://example.com/long")),
        )];
        let chunks = vec![test_chunk(Uuid::new_v4(), doc_id, &long_text)];

        let dataset_id = Uuid::new_v4();
        let db = ledger_db(dataset_id).await;
        create_web_page_nodes(
            &documents,
            &chunks,
            graph.clone(),
            &db,
            LedgerIdentity::new(None, None, dataset_id, None),
        )
        .await
        .unwrap();

        let page_id = web_page_id("https://example.com/long").to_string();
        let page = graph.get_node(&page_id).await.unwrap().unwrap();
        assert_eq!(
            page.get("content")
                .and_then(|v| v.as_str())
                .unwrap()
                .chars()
                .count(),
            500
        );
    }

    #[tokio::test]
    async fn create_web_page_nodes_skips_invalid_and_non_url_metadata() {
        let graph = Arc::new(cognee_graph::MockGraphDB::new());
        let doc_with_invalid_json =
            test_document_with_metadata(Uuid::new_v4(), Some("{not valid json".to_string()));
        let non_url_doc = test_document_with_metadata(
            Uuid::new_v4(),
            Some(
                json!({"source": "dlt", "_cognee": {"source_uri": "file:///tmp/a.csv"}})
                    .to_string(),
            ),
        );
        let bad_url_doc = test_document_with_metadata(
            Uuid::new_v4(),
            Some(json!({"_cognee": {"source_uri": "not a url"}}).to_string()),
        );
        let chunks = vec![
            test_chunk(Uuid::new_v4(), doc_with_invalid_json.base.id, "a"),
            test_chunk(Uuid::new_v4(), non_url_doc.base.id, "b"),
            test_chunk(Uuid::new_v4(), bad_url_doc.base.id, "c"),
        ];

        let dataset_id = Uuid::new_v4();
        let db = ledger_db(dataset_id).await;
        create_web_page_nodes(
            &[doc_with_invalid_json, non_url_doc, bad_url_doc],
            &chunks,
            graph.clone(),
            &db,
            LedgerIdentity::new(None, None, dataset_id, None),
        )
        .await
        .unwrap();

        assert_eq!(graph.node_count(), 0);
        assert_eq!(graph.edge_count(), 0);
    }

    #[tokio::test]
    async fn create_web_page_nodes_is_idempotent_for_edges() {
        let graph = Arc::new(cognee_graph::MockGraphDB::new());
        let doc_id = Uuid::new_v4();
        let documents = vec![test_document_with_metadata(
            doc_id,
            Some(url_metadata("https://example.com/idempotent")),
        )];
        let chunks = vec![test_chunk(Uuid::new_v4(), doc_id, "content")];

        let dataset_id = Uuid::new_v4();
        let db = ledger_db(dataset_id).await;
        let id = LedgerIdentity::new(None, None, dataset_id, None);
        create_web_page_nodes(&documents, &chunks, graph.clone(), &db, id)
            .await
            .unwrap();
        create_web_page_nodes(&documents, &chunks, graph.clone(), &db, id)
            .await
            .unwrap();

        assert_eq!(graph.node_count(), 3, "WebPage, WebSite and the chunk");
        assert_eq!(graph.edge_count(), 2);
    }

    /// A chunk the graph already holds keeps its stored version: a caller that
    /// passes an older copy (the chunks it handed to `extract_graph_from_data`,
    /// without the provenance stamps the stored ones carry) must not overwrite
    /// it, because both graph backends replace a node's whole property set on
    /// conflict. The edge to it is still written.
    #[tokio::test]
    async fn create_web_page_nodes_leaves_a_stored_chunk_as_stored() {
        use cognee_graph::GraphDBTraitExt;
        let graph = Arc::new(cognee_graph::MockGraphDB::new());
        let doc_id = Uuid::new_v4();
        let documents = vec![test_document_with_metadata(
            doc_id,
            Some(url_metadata("https://example.com/stored-chunk")),
        )];
        let chunk_id = Uuid::new_v4();
        let mut stored = test_chunk(chunk_id, doc_id, "content");
        stored.base.source_task = Some("extract_graph_from_data".into());
        graph.add_nodes(&[&stored]).await.unwrap();

        let dataset_id = Uuid::new_v4();
        let db = ledger_db(dataset_id).await;
        let id = LedgerIdentity::new(None, None, dataset_id, None);
        let stale = test_chunk(chunk_id, doc_id, "content");
        create_web_page_nodes(&documents, &[stale], graph.clone(), &db, id)
            .await
            .unwrap();

        let node = graph
            .get_node(&chunk_id.to_string())
            .await
            .unwrap()
            .expect("the chunk is still stored");
        assert_eq!(
            node.get("source_task"),
            Some(&json!("extract_graph_from_data")),
            "the stored stamp survives: {node:?}"
        );
        assert_eq!(graph.node_count(), 3, "WebPage, WebSite and the chunk");
        assert_eq!(graph.edge_count(), 2, "both edges written");
    }

    /// The extraction stage builds the WebPage / WebSite artifacts (and nothing
    /// when opted out) and writes nothing itself; persisting its output puts
    /// the two nodes and two edges in the graph. Before O4a the stage wrote
    /// them directly, which is what this test used to assert.
    #[tokio::test]
    async fn make_extract_graph_task_wires_web_page_nodes_and_respects_opt_out() {
        use cognee_embedding::MockEmbeddingEngine;
        use cognee_ontology::NoOpOntologyResolver;
        use cognee_test_utils::{MockLlm, test_task_context};
        use cognee_vector::MockVectorDB;

        async fn persist(
            graph: &Arc<cognee_graph::MockGraphDB>,
            out: ExtractedGraphData,
            db: &Arc<dyn RelationalDb>,
        ) {
            let summarized = merge_graph_and_summaries(
                out,
                SummarizedChunks {
                    summaries: vec![],
                    failures: FailureReport::default(),
                },
            );
            add_data_points(
                &summarized,
                graph.clone(),
                Arc::new(MockVectorDB::new()),
                Arc::new(MockEmbeddingEngine::new(8)),
                db.as_ref(),
                None,
                &CognifyConfig::default(),
            )
            .await
            .unwrap();
        }
        async fn web_node_count(graph: &cognee_graph::MockGraphDB) -> usize {
            let nodes = graph.get_graph_data().await.unwrap().0;
            nodes
                .iter()
                .filter(|(_, props)| {
                    matches!(
                        props.get("type").and_then(serde_json::Value::as_str),
                        Some("WebPage" | "WebSite")
                    )
                })
                .count()
        }
        async fn web_edge_count(graph: &cognee_graph::MockGraphDB) -> usize {
            let edges = graph.get_graph_data().await.unwrap().1;
            edges
                .iter()
                .filter(|(_, _, relationship, _)| {
                    relationship == "PART_OF" || relationship == "SOURCED_FROM"
                })
                .count()
        }

        let doc_id = Uuid::new_v4();
        let input = ExtractedChunks {
            chunks: vec![test_chunk(Uuid::new_v4(), doc_id, "content")],
            documents: vec![test_document_with_metadata(
                doc_id,
                Some(url_metadata("https://example.com/wired")),
            )],
            dataset_id: Uuid::new_v4(),
            user_id: None,
            tenant_id: None,
            failures: FailureReport::default(),
        };

        let graph = Arc::new(cognee_graph::MockGraphDB::new());
        let (_, ctx, db) = test_task_context().await;
        seed_dataset(&db, input.dataset_id).await;
        let task = make_extract_graph_task(
            Arc::new(MockLlm::empty()),
            graph.clone(),
            Arc::new(NoOpOntologyResolver::new()),
            db.clone(),
            CognifyConfig::default(),
        );
        let TypedTask::Async(run) = task else {
            panic!("extract graph task should be async");
        };
        let out = run(&input, ctx.clone()).await.unwrap();
        assert_eq!(graph.node_count(), 0, "the stage writes nothing");
        assert_eq!(graph.edge_count(), 0, "the stage writes nothing");
        assert_eq!(out.handoff.web_pages.len(), 1);
        let db: Arc<dyn RelationalDb> = db.clone();
        persist(&graph, *out, &db).await;
        assert_eq!(web_node_count(&graph).await, 2);
        assert_eq!(web_edge_count(&graph).await, 2);

        let graph = Arc::new(cognee_graph::MockGraphDB::new());
        let task = make_extract_graph_task(
            Arc::new(MockLlm::empty()),
            graph.clone(),
            Arc::new(NoOpOntologyResolver::new()),
            db.clone(),
            CognifyConfig::default().with_web_page_nodes(false),
        );
        let TypedTask::Async(run) = task else {
            panic!("extract graph task should be async");
        };
        let out = run(&input, ctx).await.unwrap();
        assert!(out.handoff.web_pages.is_empty());
        persist(&graph, *out, &db).await;
        assert_eq!(web_node_count(&graph).await, 0);
        assert_eq!(web_edge_count(&graph).await, 0);
    }

    #[tokio::test]
    async fn test_summarize_text_skips_dlt_chunks() {
        use cognee_test_utils::MockLlm;

        let doc_id_text = Uuid::new_v4();
        let doc_id_dlt = Uuid::new_v4();

        let mut base_text = DataPoint::new("TextDocument", None);
        base_text.id = doc_id_text;
        let text_doc = Document {
            base: base_text,
            document_type: "text".to_string(),
            name: "test.txt".to_string(),
            raw_data_location: "file:///tmp/test.txt".to_string(),
            mime_type: "text/plain".to_string(),
            extension: "txt".to_string(),
            data_id: doc_id_text,
            external_metadata: None,
        };

        let mut base_dlt = DataPoint::new("DltRowDocument", None);
        base_dlt.id = doc_id_dlt;
        let dlt_doc = Document {
            base: base_dlt,
            document_type: "dlt_row".to_string(),
            name: "dlt_row.json".to_string(),
            raw_data_location: "file:///tmp/dlt_row.json".to_string(),
            mime_type: "application/json".to_string(),
            extension: "json".to_string(),
            data_id: doc_id_dlt,
            external_metadata: None,
        };

        let text_chunk = DocumentChunk::new(
            Uuid::new_v4(),
            "Some meaningful text to summarize.".to_string(),
            5,
            0,
            "paragraph_end".to_string(),
            doc_id_text,
        );

        let dlt_chunk = DocumentChunk::new(
            Uuid::new_v4(),
            r#"{"id": 1, "name": "row"}"#.to_string(),
            3,
            0,
            "paragraph_end".to_string(),
            doc_id_dlt,
        );

        let input = ExtractedChunks {
            chunks: vec![text_chunk, dlt_chunk],
            documents: vec![text_doc, dlt_doc],
            dataset_id: Uuid::new_v4(),
            user_id: None,
            tenant_id: None,
            failures: FailureReport::default(),
        };

        // With summarization disabled, verify we get zero summaries and no panic.
        let config = CognifyConfig::default().with_summarization(false);
        let llm: Arc<dyn Llm> = Arc::new(MockLlm::empty());
        let result = summarize_text(&input, llm, &config).await.unwrap();
        assert!(result.summaries.is_empty());
        // Chunks are no longer this stage's to carry — the sibling extraction
        // branch owns them. `merge_graph_and_summaries` is what puts them back
        // together; see `fused_stage_*` below.
        assert!(result.failures.is_empty());
    }

    // ── Summarization and axis 1 ────────────────────────────────────────────

    /// Five single-chunk files, the one at `failing_index` carrying the marker
    /// the mock LLM fails on. Returned alongside the file ids in input order so
    /// a test can name which file failed and which were never reached.
    fn summarization_fixture(failing_index: usize) -> (ExtractedChunks, Vec<Uuid>) {
        let doc_ids: Vec<Uuid> = (0..5).map(|_| Uuid::new_v4()).collect();
        let chunks = doc_ids
            .iter()
            .enumerate()
            .map(|(i, doc_id)| {
                let text = if i == failing_index {
                    format!("file {i} FAILMARKER")
                } else {
                    format!("file {i} summarizes fine")
                };
                test_chunk(Uuid::new_v4(), *doc_id, &text)
            })
            .collect();
        let documents = doc_ids
            .iter()
            .map(|doc_id| test_document_with_metadata(*doc_id, None))
            .collect();
        (
            ExtractedChunks {
                chunks,
                documents,
                dataset_id: Uuid::new_v4(),
                user_id: None,
                tenant_id: None,
                failures: FailureReport::default(),
            },
            doc_ids,
        )
    }

    /// A mock that fails the marker chunk and answers every other
    /// summarization call, with one call in flight at a time so the dispatch
    /// order is the input order.
    fn summarization_llm() -> Arc<cognee_test_utils::MockLlm> {
        Arc::new(
            cognee_test_utils::MockLlm::empty()
                .with_failing_markers(vec!["FAILMARKER".to_string()])
                .with_summary_response(r#"{"summary":"s","description":"d"}"#.to_string()),
        )
    }

    fn serial_summarization_config(config: CognifyConfig) -> CognifyConfig {
        config.with_max_parallel_extractions(1)
    }

    /// The axis-1 pin for summarization. `summarize_text` referenced
    /// `FailureStop` nowhere at all: a failing chunk was recorded and the run
    /// then paid for every remaining summary, which is the opposite of what
    /// "stop spending immediately" promises. Counting LLM calls is the only
    /// assertion that catches a silent return to that — every *outcome*
    /// assertion below (the failure entry, the summaries kept) holds either
    /// way.
    #[tokio::test]
    async fn summarization_stops_dispatching_after_a_failure_under_fail_fast() {
        let (input, doc_ids) = summarization_fixture(0);
        let llm = summarization_llm();
        let config = serial_summarization_config(CognifyConfig::default());
        assert_eq!(
            config.failure_stop,
            FailureStop::FailFast,
            "the default is the case under test"
        );

        let result = summarize_text(&input, llm.clone(), &config)
            .await
            .expect("summarize_text never propagates a per-chunk failure");

        assert_eq!(
            llm.structured_calls(),
            1,
            "FailFast must stop scheduling once the first chunk failed; seeing 5 \
             means the run paid for four summaries it is about to sweep"
        );
        assert!(
            result.summaries.is_empty(),
            "nothing after the failure was dispatched, so nothing was summarized"
        );
        assert_eq!(
            result
                .failures
                .failed_items()
                .iter()
                .copied()
                .collect::<Vec<_>>(),
            [doc_ids[0]]
        );
        // The undispatched files must not end the run marked complete, so they
        // are unreached rather than silently kept summary-less.
        assert_eq!(
            result
                .failures
                .unreached_items()
                .iter()
                .copied()
                .collect::<std::collections::BTreeSet<_>>(),
            doc_ids[1..].iter().copied().collect(),
        );
    }

    /// The other half of the axis: `RunToEnd` still pays for the whole run, and
    /// keeps every summary it paid for.
    #[tokio::test]
    async fn summarization_under_run_to_end_dispatches_every_chunk() {
        let (input, doc_ids) = summarization_fixture(0);
        let llm = summarization_llm();
        let config = serial_summarization_config(
            CognifyConfig::default().with_failure_stop(FailureStop::RunToEnd),
        );

        let result = summarize_text(&input, llm.clone(), &config)
            .await
            .expect("RunToEnd collects rather than propagates");

        assert_eq!(llm.structured_calls(), 5);
        assert_eq!(result.summaries.len(), 4, "the completed work is kept");
        assert_eq!(
            result
                .failures
                .failed_items()
                .iter()
                .copied()
                .collect::<Vec<_>>(),
            [doc_ids[0]]
        );
        assert!(
            result.failures.unreached_items().is_empty(),
            "nothing went undispatched"
        );
    }

    /// `FailFast` is not on its own a reason to stop here. With
    /// `tolerate_summarization_failures` on, a failed summary fails no item, so
    /// there is no fatal failure for the axis to stop on and the remaining
    /// summaries are still worth paying for.
    #[tokio::test]
    async fn a_tolerated_summarization_failure_does_not_stop_the_run() {
        let (input, _doc_ids) = summarization_fixture(0);
        let llm = summarization_llm();
        let config = serial_summarization_config(
            CognifyConfig::default().with_summarization_failure_tolerance(true),
        );

        let result = summarize_text(&input, llm.clone(), &config)
            .await
            .expect("a tolerated failure is not an error");

        assert_eq!(
            llm.structured_calls(),
            5,
            "a failure that fails nothing must not stop the stage"
        );
        assert_eq!(result.summaries.len(), 4);
        assert!(result.failures.failed_items().is_empty());
        assert!(result.failures.unreached_items().is_empty());
        assert_eq!(result.failures.summarization_failures(), 1);
    }

    // ── The fused extract-and-summarize stage ───────────────────────────────

    /// A graph response with one edge between two nodes, so the extraction
    /// branch produces entities rather than nothing.
    fn canned_graph_response() -> String {
        serde_json::json!({
            "nodes": [
                {"id": "alice", "name": "Alice", "type": "PERSON", "description": "A person."},
                {"id": "acme", "name": "Acme", "type": "ORGANIZATION", "description": "A company."}
            ],
            "edges": [{
                "source_node_id": "alice",
                "target_node_id": "acme",
                "relationship_name": "works_at",
                "description": "Alice works at Acme."
            }]
        })
        .to_string()
    }

    /// The fused stage must produce what the two sequential stages produced:
    /// the graph half's entities *and* the summarization half's summaries, in
    /// one `SummarizedData`, with each half's own `source_task` stamp intact.
    ///
    /// The stamps are the part worth pinning. Fusing the stages does not fuse
    /// their provenance — `e2e-cross-sdk/harness/test_provenance_parity.py`
    /// expects both literals, and both halves share rank 3 because Python has
    /// one task here (see [`CLASSIFY_DOCUMENTS_TASK_RANK`]).
    #[tokio::test]
    async fn fused_stage_merges_both_halves_and_keeps_their_stamps() {
        use cognee_ontology::NoOpOntologyResolver;
        use cognee_test_utils::{MockLlm, test_task_context};

        let doc_id = Uuid::new_v4();
        let input = ExtractedChunks {
            chunks: vec![test_chunk(Uuid::new_v4(), doc_id, "Alice works at Acme.")],
            documents: vec![test_document_with_metadata(doc_id, None)],
            dataset_id: Uuid::new_v4(),
            user_id: None,
            tenant_id: None,
            failures: FailureReport::default(),
        };

        let llm = Arc::new(
            MockLlm::new(vec![canned_graph_response()])
                .with_summary_response(r#"{"summary":"s","description":"d"}"#.to_string()),
        );
        let graph = Arc::new(cognee_graph::MockGraphDB::new());
        let (_, ctx, db) = test_task_context().await;
        seed_dataset(&db, input.dataset_id).await;

        let task = make_extract_graph_and_summarize_task(
            llm,
            graph,
            Arc::new(NoOpOntologyResolver::new()),
            db.clone(),
            CognifyConfig::default(),
        );
        let TypedTask::Async(run) = task else {
            panic!("the fused stage must be a single async task");
        };
        let out = run(&input, ctx).await.expect("neither branch failed");

        assert!(
            !out.entities.is_empty(),
            "the graph half's output must survive the merge"
        );
        assert_eq!(
            out.summaries.len(),
            1,
            "the summarization half's output must survive the merge"
        );
        assert_eq!(out.chunks.len(), 1);
        assert_eq!(out.documents.len(), 1);

        assert_eq!(
            out.entities[0].entity.base.source_task.as_deref(),
            Some(EXTRACT_GRAPH_TASK_NAME)
        );
        assert_eq!(
            out.summaries[0].base.source_task.as_deref(),
            Some(EXTRACT_GRAPH_AND_SUMMARIZE_TASK_NAME)
        );
        // Python's extraction stamp writes no rank on entities (SDK-1828 N7).
        assert_eq!(out.entities[0].entity.base.topological_rank, Some(0));
        assert_eq!(
            out.summaries[0].base.topological_rank,
            Some(SUMMARIZE_TEXT_TASK_RANK)
        );
    }

    /// The wall-clock claim, pinned end to end: the extraction call and the
    /// summarization call are in flight at the same time.
    ///
    /// Asserted with a two-party barrier rather than a stopwatch — the LLM does
    /// not answer either call until *both* have arrived, so the stage can only
    /// finish if the two branches overlapped. Every other test in this file
    /// passes just as well against the old sequential pair of stages; this one
    /// is the only thing that fails if the fusion is undone. Run under a
    /// timeout so that shows up as a failure rather than a hung suite.
    #[tokio::test]
    async fn fused_stage_has_both_llm_calls_in_flight_at_once() {
        use cognee_llm::types::{GenerationOptions, GenerationResponse, Message};
        use cognee_llm::{LlmError, LlmResult};
        use cognee_ontology::NoOpOntologyResolver;
        use cognee_test_utils::test_task_context;

        /// Answers a structured-output call only once its sibling has also
        /// arrived. A sequential pipeline deadlocks on the first call.
        struct RendezvousLlm {
            barrier: tokio::sync::Barrier,
            graph_response: String,
            summary_response: String,
        }

        #[async_trait::async_trait]
        impl Llm for RendezvousLlm {
            async fn generate(
                &self,
                _messages: Vec<Message>,
                _options: Option<GenerationOptions>,
            ) -> LlmResult<GenerationResponse> {
                Err(LlmError::FeatureNotSupported(
                    "this probe only serves structured output".to_string(),
                ))
            }

            async fn create_structured_output_with_messages_raw(
                &self,
                _messages: Vec<Message>,
                json_schema: &serde_json::Value,
                _options: Option<GenerationOptions>,
            ) -> LlmResult<serde_json::Value> {
                let is_summary = json_schema
                    .get("properties")
                    .and_then(|p| p.get("summary"))
                    .is_some();
                self.barrier.wait().await;
                let raw = if is_summary {
                    &self.summary_response
                } else {
                    &self.graph_response
                };
                serde_json::from_str(raw).map_err(|e| {
                    LlmError::DeserializationError(format!("probe response is not JSON: {e}"))
                })
            }

            fn model(&self) -> &str {
                "rendezvous-probe"
            }
        }

        let doc_id = Uuid::new_v4();
        let input = ExtractedChunks {
            chunks: vec![test_chunk(Uuid::new_v4(), doc_id, "Alice works at Acme.")],
            documents: vec![test_document_with_metadata(doc_id, None)],
            dataset_id: Uuid::new_v4(),
            user_id: None,
            tenant_id: None,
            failures: FailureReport::default(),
        };

        let llm = Arc::new(RendezvousLlm {
            barrier: tokio::sync::Barrier::new(2),
            graph_response: canned_graph_response(),
            summary_response: r#"{"summary":"s","description":"d"}"#.to_string(),
        });
        let (_, ctx, db) = test_task_context().await;
        seed_dataset(&db, input.dataset_id).await;

        let task = make_extract_graph_and_summarize_task(
            llm,
            Arc::new(cognee_graph::MockGraphDB::new()),
            Arc::new(NoOpOntologyResolver::new()),
            db.clone(),
            CognifyConfig::default(),
        );
        let TypedTask::Async(run) = task else {
            panic!("the fused stage must be a single async task");
        };

        let out = tokio::time::timeout(std::time::Duration::from_secs(10), run(&input, ctx))
            .await
            .expect("sequential stages would deadlock on the barrier")
            .expect("neither branch failed");

        assert!(!out.entities.is_empty());
        assert_eq!(out.summaries.len(), 1);
    }

    /// Summarization no longer sees extraction's post-abort chunk filtering, so
    /// the merge has to apply it. Keeping a summary for a file the sweep is
    /// about to remove is the partial-file shape invariant I2 exists to
    /// prevent.
    #[test]
    fn merge_drops_summaries_of_chunks_extraction_excluded() {
        let kept_doc = Uuid::new_v4();
        let dropped_doc = Uuid::new_v4();
        let kept_chunk = test_chunk(Uuid::new_v4(), kept_doc, "kept");
        let dropped_chunk = test_chunk(Uuid::new_v4(), dropped_doc, "dropped");

        // Extraction aborted and excluded `dropped_doc`'s chunk.
        let graph = ExtractedGraphData {
            chunks: vec![kept_chunk.clone()],
            documents: vec![test_document_with_metadata(kept_doc, None)],
            entities: vec![],
            timestamps: vec![],
            edges: vec![],
            claimed_existing_edges: vec![],
            handoff: PersistHandoff::default(),
            producers: ArtifactProducers::default(),
            dynamic_graphs: vec![],
            backend_summaries: vec![],
            dataset_id: Uuid::new_v4(),
            user_id: None,
            tenant_id: None,
            failures: FailureReport::default(),
        };
        // Summarization, running concurrently, summarized both.
        let summarized = SummarizedChunks {
            summaries: vec![
                TextSummary::new(kept_chunk.base.id, "kept".into(), None, "mock".into()),
                TextSummary::new(dropped_chunk.base.id, "dropped".into(), None, "mock".into()),
            ],
            failures: FailureReport::default(),
        };

        let merged = merge_graph_and_summaries(graph, summarized);

        assert_eq!(
            merged
                .summaries
                .iter()
                .map(|s| s.made_from)
                .collect::<Vec<_>>(),
            [Some(kept_chunk.base.id)],
            "only the surviving chunk's summary is kept"
        );
    }

    /// A summarization failure on a chunk extraction abandoned must not push
    /// the run toward fatal.
    ///
    /// Sequentially this was unreachable: summarization only ever saw
    /// extraction's surviving chunks. Concurrently it works the full list, so
    /// it can fail a chunk of a file the abort already excluded — and
    /// `chunk_failure_ratio` is what decides fatality under `FailedItems`.
    /// Charging it would make the fused stage fail runs the sequential one
    /// tolerated.
    #[test]
    fn merge_keeps_abandoned_chunks_out_of_the_failure_ratio() {
        // Three files, one chunk each. Extraction fails the first, which under
        // `FailFast` leaves the third undispatched; the abort excludes both,
        // and only `kept_doc` survives. Summarization, running the full list,
        // fails the *undispatched* file's chunk — a chunk extraction never
        // charged, so this is the case a set union alone cannot fix.
        let kept_doc = Uuid::new_v4();
        let failed_doc = Uuid::new_v4();
        let unreached_doc = Uuid::new_v4();
        let kept_chunk = test_chunk(Uuid::new_v4(), kept_doc, "kept");
        let failed_chunk = test_chunk(Uuid::new_v4(), failed_doc, "failed");
        let unreached_chunk = test_chunk(Uuid::new_v4(), unreached_doc, "unreached");

        let mut extraction_failures = FailureReport::default();
        extraction_failures.note_totals(3, 3);
        extraction_failures.record(StageFailure {
            stage: FailureStage::GraphExtraction,
            data_id: failed_doc,
            chunk_id: Some(failed_chunk.base.id),
            error: "extraction failed".to_string(),
            fails_item: true,
        });
        extraction_failures.mark_unreached(unreached_doc);
        let graph = ExtractedGraphData {
            chunks: vec![kept_chunk.clone()],
            documents: vec![test_document_with_metadata(kept_doc, None)],
            entities: vec![],
            timestamps: vec![],
            edges: vec![],
            claimed_existing_edges: vec![],
            handoff: PersistHandoff::default(),
            producers: ArtifactProducers::default(),
            dynamic_graphs: vec![],
            backend_summaries: vec![],
            dataset_id: Uuid::new_v4(),
            user_id: None,
            tenant_id: None,
            failures: extraction_failures,
        };

        let mut own = FailureReport::default();
        own.record(StageFailure {
            stage: FailureStage::Summarization,
            data_id: unreached_doc,
            chunk_id: Some(unreached_chunk.base.id),
            error: "summary failed".to_string(),
            fails_item: true,
        });
        let merged = merge_graph_and_summaries(
            graph,
            SummarizedChunks {
                summaries: vec![],
                failures: own,
            },
        );

        // One distinct chunk of three — extraction's own, which is what the
        // ratio is meant to measure. Exactly the sequential pipeline's value;
        // unscoped it would be 2/3, which crosses a threshold 1/3 does not.
        assert!(
            (merged.failures.chunk_failure_ratio() - 1.0 / 3.0).abs() < f64::EPSILON,
            "expected 1 failed chunk of 3, got a ratio of {}",
            merged.failures.chunk_failure_ratio()
        );
        // The failure itself is still reported — only the numerator is scoped.
        assert_eq!(merged.failures.total(), 2);
        assert!(merged.failures.failed_items().contains(&unreached_doc));
    }

    /// The scoping above must not swallow a summarization failure on a chunk
    /// that *did* survive — that one is the ratio's business as much as
    /// extraction's.
    #[test]
    fn merge_counts_summarization_failures_on_surviving_chunks() {
        let doc = Uuid::new_v4();
        let chunk = test_chunk(Uuid::new_v4(), doc, "kept");

        let mut extraction_failures = FailureReport::default();
        extraction_failures.note_totals(1, 2);
        let graph = ExtractedGraphData {
            chunks: vec![chunk.clone()],
            documents: vec![test_document_with_metadata(doc, None)],
            entities: vec![],
            timestamps: vec![],
            edges: vec![],
            claimed_existing_edges: vec![],
            handoff: PersistHandoff::default(),
            producers: ArtifactProducers::default(),
            dynamic_graphs: vec![],
            backend_summaries: vec![],
            dataset_id: Uuid::new_v4(),
            user_id: None,
            tenant_id: None,
            failures: extraction_failures,
        };

        let mut own = FailureReport::default();
        own.record(StageFailure {
            stage: FailureStage::Summarization,
            data_id: doc,
            chunk_id: Some(chunk.base.id),
            error: "summary failed".to_string(),
            fails_item: true,
        });
        let merged = merge_graph_and_summaries(
            graph,
            SummarizedChunks {
                summaries: vec![],
                failures: own,
            },
        );

        assert!(
            (merged.failures.chunk_failure_ratio() - 0.5).abs() < f64::EPSILON,
            "a surviving chunk's summarization failure still counts, got {}",
            merged.failures.chunk_failure_ratio()
        );
    }

    /// Both branches start from the same upstream report but only extraction
    /// carries it forward, so the merge must not count the upstream failure
    /// twice — the reason `summarize_text` starts from an empty report.
    #[test]
    fn merge_absorbs_the_summarization_failures_without_double_counting() {
        let upstream_item = Uuid::new_v4();
        let summarization_item = Uuid::new_v4();

        let mut upstream = FailureReport::default();
        upstream.note_totals(2, 2);
        upstream.record(StageFailure {
            stage: FailureStage::Chunking,
            data_id: upstream_item,
            chunk_id: None,
            error: "upstream".to_string(),
            fails_item: true,
        });

        let graph = ExtractedGraphData {
            chunks: vec![],
            documents: vec![],
            entities: vec![],
            timestamps: vec![],
            edges: vec![],
            claimed_existing_edges: vec![],
            handoff: PersistHandoff::default(),
            producers: ArtifactProducers::default(),
            dynamic_graphs: vec![],
            backend_summaries: vec![],
            dataset_id: Uuid::new_v4(),
            user_id: None,
            tenant_id: None,
            // Extraction is the branch that forwards the upstream report.
            failures: upstream,
        };

        let mut own = FailureReport::default();
        own.record(StageFailure {
            stage: FailureStage::Summarization,
            data_id: summarization_item,
            chunk_id: Some(Uuid::new_v4()),
            error: "summary".to_string(),
            fails_item: true,
        });
        let summarized = SummarizedChunks {
            summaries: vec![],
            failures: own,
        };

        let merged = merge_graph_and_summaries(graph, summarized);

        assert_eq!(
            merged.failures.total(),
            2,
            "one upstream + one summarization"
        );
        assert_eq!(merged.failures.summarization_failures(), 1);
        assert_eq!(merged.failures.failed_items().len(), 2);
        assert_eq!(
            (
                merged.failures.total_items(),
                merged.failures.total_chunks()
            ),
            (2, 2),
            "the run denominators survive the merge"
        );
    }

    /// Regression guard: an image document must produce ≥1 chunk and must NOT
    /// return `CognifyError::UnsupportedDocumentType`.
    #[cfg(feature = "image-loader")]
    #[tokio::test]
    async fn test_image_document_produces_chunks() {
        use cognee_ingestion::loaders::image::ImageLoader;
        use cognee_test_utils::MockLlm;

        let storage = Arc::new(MockStorage::new());
        // Store fake image bytes so the loader can retrieve them.
        let location = storage
            .store(b"fake-image-bytes", "test.jpg")
            .await
            .expect("MockStorage store should succeed");

        let doc_id = Uuid::new_v4();
        let mut base = DataPoint::new("ImageDocument", None);
        base.id = doc_id;
        base.set_metadata("index_fields", serde_json::json!(["name"]));
        let doc = Document {
            base,
            document_type: "image".to_string(),
            name: "test.jpg".to_string(),
            raw_data_location: location,
            mime_type: "image/jpeg".to_string(),
            extension: "jpg".to_string(),
            data_id: doc_id,
            external_metadata: None,
        };

        let input = ClassifiedDocuments {
            failures: FailureReport::default(),
            documents: vec![doc],
            dataset_id: Uuid::new_v4(),
            user_id: None,
            tenant_id: None,
        };

        // Build a registry that contains an ImageLoader backed by a MockLlm
        // that returns a vision description.
        let mock_llm = Arc::new(
            MockLlm::new(vec![])
                .with_vision_responses(vec!["An image description for testing.".to_string()]),
        );
        let mut registry = LoaderRegistry::default();
        registry.register("image", Arc::new(ImageLoader::new(mock_llm)));

        let result = extract_chunks_from_documents(
            &input,
            &*storage,
            100,
            TokenCounterKind::Word,
            TokenCountMode::Span,
            None,
            &registry,
            CognifyConfig::default().failure_policy(),
            None,
        )
        .await;

        // Must not be UnsupportedDocumentType — that is the regression we guard.
        assert!(
            !matches!(result, Err(CognifyError::UnsupportedDocumentType(_))),
            "image document must not produce UnsupportedDocumentType"
        );
        let chunks = result.expect("extract_chunks_from_documents should succeed for image docs");
        assert!(
            !chunks.chunks.is_empty(),
            "image document should produce at least one chunk"
        );
    }

    /// Regression guard: an audio document must produce ≥1 chunk and must NOT
    /// return `CognifyError::UnsupportedDocumentType`.
    #[cfg(feature = "audio-loader")]
    #[tokio::test]
    async fn test_audio_document_produces_chunks() {
        use cognee_ingestion::loaders::audio::AudioLoader;
        use cognee_llm::TranscriptionOutput;
        use cognee_test_utils::MockTranscriber;

        let storage = Arc::new(MockStorage::new());
        // Store fake audio bytes so the loader can retrieve them.
        let location = storage
            .store(b"fake-audio-bytes", "test.mp3")
            .await
            .expect("MockStorage store should succeed");

        let doc_id = Uuid::new_v4();
        let mut base = DataPoint::new("AudioDocument", None);
        base.id = doc_id;
        base.set_metadata("index_fields", serde_json::json!(["name"]));
        let doc = Document {
            base,
            document_type: "audio".to_string(),
            name: "test.mp3".to_string(),
            raw_data_location: location,
            mime_type: "audio/mpeg".to_string(),
            extension: "mp3".to_string(),
            data_id: doc_id,
            external_metadata: None,
        };

        let input = ClassifiedDocuments {
            failures: FailureReport::default(),
            documents: vec![doc],
            dataset_id: Uuid::new_v4(),
            user_id: None,
            tenant_id: None,
        };

        // Build a registry that contains an AudioLoader backed by a MockTranscriber.
        let mock_transcriber = Arc::new(MockTranscriber::new(
            "mock-whisper",
            vec![TranscriptionOutput {
                text: "Test transcript.".to_string(),
                language: None,
                duration: None,
            }],
        ));
        let mut registry = LoaderRegistry::default();
        registry.register("audio", Arc::new(AudioLoader::new(mock_transcriber)));

        let result = extract_chunks_from_documents(
            &input,
            &*storage,
            100,
            TokenCounterKind::Word,
            TokenCountMode::Span,
            None,
            &registry,
            CognifyConfig::default().failure_policy(),
            None,
        )
        .await;

        // Must not be UnsupportedDocumentType — that is the regression we guard.
        assert!(
            !matches!(result, Err(CognifyError::UnsupportedDocumentType(_))),
            "audio document must not produce UnsupportedDocumentType"
        );
        let chunks = result.expect("extract_chunks_from_documents should succeed for audio docs");
        assert!(
            !chunks.chunks.is_empty(),
            "audio document should produce at least one chunk"
        );
    }

    /// Regression guard: `.html`/`.htm` files must be classified (not silently
    /// dropped).  Before the `html-loader` feature was added,
    /// `extension_to_doc_type("html")` returned `None` so `classify_documents`
    /// produced an empty Vec — this test would have failed then.
    #[test]
    fn classify_html_extension_not_dropped() {
        for ext in ["html", "htm"] {
            let data = Data::builder(
                Uuid::new_v4(),
                format!("page.{ext}"),
                format!("/storage/page.{ext}"),
                format!("file:///page.{ext}"),
                ext,
                "text/html",
                "hash_html",
                Uuid::new_v4(),
            )
            .build();

            let input = CognifyInput {
                data_items: vec![data],
                dataset_id: Uuid::new_v4(),
                user_id: None,
                tenant_id: None,
            };
            let result = classify_documents(&input, FailurePolicy::default())
                .expect("classify should not error");
            assert_eq!(
                result.documents.len(),
                1,
                ".{ext} file must not be dropped by classify_documents"
            );
            assert_eq!(
                result.documents[0].document_type, "html",
                ".{ext} must classify as document_type=\"html\""
            );
            // Cross-SDK parity: Python's BeautifulSoupLoader stores TextDocument nodes.
            assert_eq!(
                result.documents[0].base.data_type, "TextDocument",
                ".{ext} must carry data_type=\"TextDocument\" for Python DB parity"
            );
        }
    }

    /// Regression guard: the classify → load → chunk pipeline for an HTML file
    /// must produce text chunks (not an `UnsupportedDocumentType` error).
    ///
    /// Before this feature:
    ///  1. `classify_documents` would return an empty Vec for `.html` files
    ///     (extension was not mapped).
    ///  2. Even if the document type was forced to "html", `extract_chunks_from_documents`
    ///     would return `CognifyError::UnsupportedDocumentType("html")` because no
    ///     loader was registered.
    /// Both regressions are guarded here end-to-end.
    #[cfg(feature = "html-loader")]
    #[tokio::test]
    async fn classify_then_chunk_html_end_to_end() {
        let storage = Arc::new(MockStorage::new());
        let html = b"<html><head><title>Guide</title></head><body><p>The quick brown fox.</p></body></html>";
        let location = storage
            .store(html, "guide.html")
            .await
            .expect("MockStorage store should succeed");

        let data = Data::builder(
            Uuid::new_v4(),
            "guide.html",
            &location, // raw_data_location == storage path so retrieve() can find it
            "file:///guide.html",
            "html",
            "text/html",
            "hash_guide_html",
            Uuid::new_v4(),
        )
        .build();

        let input = CognifyInput {
            data_items: vec![data],
            dataset_id: Uuid::new_v4(),
            user_id: None,
            tenant_id: None,
        };

        // Regression 1: classify must not drop the HTML file.
        let classified = classify_documents(&input, FailurePolicy::default())
            .expect("classify_documents must succeed for html");
        assert_eq!(
            classified.documents.len(),
            1,
            "classify_documents must not drop the .html file"
        );
        assert_eq!(classified.documents[0].document_type, "html");

        // Regression 2: the HtmlLoader must be dispatched and produce chunks.
        let registry = LoaderRegistry::default();
        let result = extract_chunks_from_documents(
            &classified,
            &*storage,
            100,
            TokenCounterKind::Word,
            TokenCountMode::Span,
            None,
            &registry,
            CognifyConfig::default().failure_policy(),
            None,
        )
        .await;

        assert!(
            !matches!(result, Err(CognifyError::UnsupportedDocumentType(_))),
            "html loader must be registered (UnsupportedDocumentType must not occur)"
        );
        let chunks = result.expect("extract_chunks_from_documents must succeed for html");
        assert!(
            !chunks.chunks.is_empty(),
            "html file must produce at least one chunk"
        );
        assert!(
            chunks
                .chunks
                .iter()
                .any(|c| c.text.contains("quick brown fox")),
            "extracted text must appear in chunks (HTML tags must be stripped)"
        );
    }

    /// Regression guard: an HTML document must produce ≥1 chunk via the
    /// always-registered `HtmlLoader` and must NOT return
    /// `CognifyError::UnsupportedDocumentType`.
    #[cfg(feature = "html-loader")]
    #[tokio::test]
    async fn test_html_document_produces_chunks() {
        let storage = Arc::new(MockStorage::new());
        let html =
            b"<html><head><title>T</title></head><body><h1>Heading</h1><p>Body text here.</p></body></html>";
        let location = storage
            .store(html, "test.html")
            .await
            .expect("MockStorage store should succeed");

        let doc_id = Uuid::new_v4();
        // Cross-SDK parity: HTML docs carry the TextDocument data_type.
        let mut base = DataPoint::new("TextDocument", None);
        base.id = doc_id;
        base.set_metadata("index_fields", serde_json::json!(["name"]));
        let doc = Document {
            base,
            document_type: "html".to_string(),
            name: "test.html".to_string(),
            raw_data_location: location,
            mime_type: "text/html".to_string(),
            extension: "html".to_string(),
            data_id: doc_id,
            external_metadata: None,
        };

        let input = ClassifiedDocuments {
            failures: FailureReport::default(),
            documents: vec![doc],
            dataset_id: Uuid::new_v4(),
            user_id: None,
            tenant_id: None,
        };

        // The HtmlLoader is part of the default registry when the feature is on.
        let registry = LoaderRegistry::default();

        let result = extract_chunks_from_documents(
            &input,
            &*storage,
            100,
            TokenCounterKind::Word,
            TokenCountMode::Span,
            None,
            &registry,
            CognifyConfig::default().failure_policy(),
            None,
        )
        .await;

        assert!(
            !matches!(result, Err(CognifyError::UnsupportedDocumentType(_))),
            "html document must not produce UnsupportedDocumentType"
        );
        let chunks = result.expect("extract_chunks_from_documents should succeed for html docs");
        assert!(
            !chunks.chunks.is_empty(),
            "html document should produce at least one chunk"
        );
        // The extracted text (not raw HTML tags) should reach the chunk.
        assert!(
            chunks.chunks.iter().any(|c| c.text.contains("Body text")),
            "extracted HTML text should appear in chunks"
        );
    }

    // ── build_loader_registry wiring tests ────────────────────────────────────

    /// `build_loader_registry` must always register an image loader when the
    /// `image-loader` feature is enabled.
    #[cfg(feature = "image-loader")]
    #[test]
    fn test_build_loader_registry_includes_image() {
        use cognee_test_utils::MockLlm;

        let llm: Arc<dyn Llm> = Arc::new(MockLlm::empty());
        let config = CognifyConfig::default();
        let registry = build_loader_registry(&llm, &config);
        assert!(
            registry.get("image").is_some(),
            "build_loader_registry must include \"image\" loader when image-loader feature is on"
        );
    }

    /// `build_loader_registry` must register an audio loader when a transcriber
    /// is set on the config AND the `audio-loader` feature is enabled.
    #[cfg(feature = "audio-loader")]
    #[test]
    fn test_build_loader_registry_includes_audio_when_transcriber_set() {
        use cognee_llm::TranscriptionOutput;
        use cognee_test_utils::MockTranscriber;

        let llm: Arc<dyn Llm> = Arc::new(cognee_test_utils::MockLlm::empty());
        let transcriber: Arc<dyn cognee_llm::Transcriber> = Arc::new(MockTranscriber::new(
            "mock",
            vec![TranscriptionOutput {
                text: "hi".to_string(),
                language: None,
                duration: None,
            }],
        ));
        let config = CognifyConfig::default().with_transcriber(transcriber);
        let registry = build_loader_registry(&llm, &config);
        assert!(
            registry.get("audio").is_some(),
            "build_loader_registry must include \"audio\" loader when transcriber is set"
        );
    }

    /// Without a transcriber on the config, no audio loader should be
    /// registered — audio stays gracefully unsupported (D5).
    #[cfg(feature = "audio-loader")]
    #[test]
    fn test_build_loader_registry_no_audio_without_transcriber() {
        let llm: Arc<dyn Llm> = Arc::new(cognee_test_utils::MockLlm::empty());
        let config = CognifyConfig::default(); // no transcriber
        let registry = build_loader_registry(&llm, &config);
        assert!(
            registry.get("audio").is_none(),
            "build_loader_registry must NOT include \"audio\" loader when transcriber is None"
        );
    }

    // ── Ownership is recorded before artifacts exist (I1) ────────────────

    fn ownership_canned_graph() -> String {
        json!({
            "nodes": [
                {"id": "alice", "name": "Alice", "type": "PERSON", "description": "A person."},
                {"id": "acme", "name": "Acme", "type": "ORGANIZATION", "description": "A company."}
            ],
            "edges": [{
                "source_node_id": "alice",
                "target_node_id": "acme",
                "relationship_name": "works_at",
                "description": "Alice works at Acme."
            }]
        })
        .to_string()
    }

    fn ownership_input(dataset_id: Uuid, doc_id: Uuid, user_id: Option<Uuid>) -> ExtractedChunks {
        ExtractedChunks {
            chunks: vec![test_chunk(Uuid::new_v4(), doc_id, "Alice works at Acme.")],
            documents: vec![test_document_with_metadata(doc_id, None)],
            dataset_id,
            user_id,
            tenant_id: None,
            failures: FailureReport::default(),
        }
    }

    async fn run_extraction(
        input: &ExtractedChunks,
        graph: Arc<dyn GraphDBTrait>,
        db: &dyn RelationalDb,
        run_id: Option<Uuid>,
    ) -> Result<ExtractedGraphData, CognifyError> {
        use cognee_ontology::NoOpOntologyResolver;
        use cognee_test_utils::MockLlm;

        extract_graph_from_data(
            input,
            Arc::new(MockLlm::new(vec![ownership_canned_graph()])),
            graph,
            Arc::new(NoOpOntologyResolver::new()),
            db,
            run_id,
            &CognifyConfig::default(),
            None,
            None,
        )
        .await
    }

    /// The extraction stage claims the entities and edges it is about to write
    /// *before* the graph sees them: with the graph write failing, the stage
    /// returns `Err` and the ownership rows are there anyway.
    ///
    /// This is the test that fails against the previous ordering, where the
    /// stage wrote to the graph and never touched the relational database at
    /// all — so a run that died here left entities nothing could find, and the
    /// extraction dedup filter then hid their edges from every retry.
    #[tokio::test]
    async fn extract_graph_records_ownership_before_the_graph_write() {
        use cognee_database::ops::graph_storage::{get_edges_by_dataset, get_nodes_by_dataset};

        let dataset_id = Uuid::new_v4();
        let db = ledger_db(dataset_id).await;
        let graph = Arc::new(cognee_graph::MockGraphDB::new());
        graph.set_add_nodes_error("graph is down");

        let input = ownership_input(dataset_id, Uuid::new_v4(), Some(Uuid::new_v4()));
        let result = run_extraction(&input, graph.clone(), &db, Some(Uuid::new_v4())).await;

        assert!(result.is_err(), "the failing graph write must surface");
        assert_eq!(graph.node_count(), 0, "no entity reached the graph");

        let nodes = get_nodes_by_dataset(&db, dataset_id).await.expect("query");
        let rows_of = |node_type: &str| {
            nodes
                .iter()
                .filter(|row| row.node_type == node_type)
                .count()
        };
        assert_eq!(
            rows_of("Entity"),
            2,
            "both extracted entities are claimed even though the write failed"
        );
        // PERSON and ORGANIZATION, each with its document's row and no
        // nil-`data_id` guard row (SDK-1694 O6), as `persist_group` claims them.
        assert_eq!(
            rows_of("EntityType"),
            2,
            "both entity types are claimed too"
        );
        assert!(
            nodes
                .iter()
                .filter(|row| row.node_type == "EntityType")
                .all(|row| row.data_id == input.documents[0].base.id),
            "each type row names the declaring document, none is nil"
        );
        assert_eq!(nodes.len(), 4);
        let edges = get_edges_by_dataset(&db, dataset_id).await.expect("query");
        assert_eq!(edges.len(), 1, "the semantic edge is claimed too");
    }

    /// Every ownership row the extraction stage writes names the run that
    /// created the artifact.
    #[tokio::test]
    async fn extract_graph_stamps_the_run_id_on_entity_and_edge_rows() {
        use cognee_database::ops::graph_storage::{get_edges_by_dataset, get_nodes_by_dataset};

        let dataset_id = Uuid::new_v4();
        let db = ledger_db(dataset_id).await;
        let graph: Arc<dyn GraphDBTrait> = Arc::new(cognee_graph::MockGraphDB::new());
        let run_id = Uuid::new_v4();

        let input = ownership_input(dataset_id, Uuid::new_v4(), Some(Uuid::new_v4()));
        run_extraction(&input, graph, &db, Some(run_id))
            .await
            .expect("extraction must succeed");

        let nodes = get_nodes_by_dataset(&db, dataset_id).await.expect("query");
        assert!(!nodes.is_empty());
        assert!(
            nodes.iter().all(|row| row.pipeline_run_id == Some(run_id)),
            "every entity row names the run that created it"
        );
        let edges = get_edges_by_dataset(&db, dataset_id).await.expect("query");
        assert!(!edges.is_empty());
        assert!(
            edges.iter().all(|row| row.pipeline_run_id == Some(run_id)),
            "every semantic-edge row names the run that created it"
        );
    }

    /// A task driven outside a pipeline executor has no run to name. Those rows
    /// are written with a NULL run id — permanently exempt from every
    /// run-scoped query — rather than the stage refusing to run.
    #[tokio::test]
    async fn ownership_rows_carry_a_null_run_id_outside_a_pipeline_run() {
        use cognee_database::ops::graph_storage::get_nodes_by_dataset;

        let dataset_id = Uuid::new_v4();
        let db = ledger_db(dataset_id).await;
        let graph: Arc<dyn GraphDBTrait> = Arc::new(cognee_graph::MockGraphDB::new());

        let input = ownership_input(dataset_id, Uuid::new_v4(), Some(Uuid::new_v4()));
        run_extraction(&input, graph, &db, None)
            .await
            .expect("a missing run id is not an error");

        let nodes = get_nodes_by_dataset(&db, dataset_id).await.expect("query");
        assert!(!nodes.is_empty(), "the rows are still written");
        assert!(nodes.iter().all(|row| row.pipeline_run_id.is_none()));
    }

    /// A run that identified no user still writes the ledger, owned by the
    /// configured default user. Before this the whole write was skipped, so
    /// those deployments had no ownership records at all.
    #[tokio::test]
    async fn ownership_rows_use_the_default_user_when_none_is_identified() {
        use cognee_database::ops::graph_storage::get_nodes_by_dataset;

        let dataset_id = Uuid::new_v4();
        let doc_id = Uuid::new_v4();
        let db = ledger_db(dataset_id).await;
        let graph: Arc<dyn GraphDBTrait> = Arc::new(cognee_graph::MockGraphDB::new());

        let input = ownership_input(dataset_id, doc_id, None);
        run_extraction(&input, graph, &db, None)
            .await
            .expect("extraction must succeed");

        let nodes = get_nodes_by_dataset(&db, dataset_id).await.expect("query");
        assert!(!nodes.is_empty());
        assert!(
            nodes
                .iter()
                .all(|row| row.user_id == DEFAULT_LEDGER_USER_ID),
            "the rows resolve to the default ledger user"
        );
        // And the row id is derived from that resolved user, not from a
        // placeholder the delete path would never reproduce.
        let row = &nodes[0];
        assert_eq!(
            row.id,
            provenance_node_id(None, DEFAULT_LEDGER_USER_ID, dataset_id, doc_id, row.slug)
        );
    }

    /// `add_data_points` claims every artifact it is about to write before the
    /// first of them exists — asserted at the vector seam, the last store it
    /// touches and the one the ledger write used to run after.
    #[tokio::test]
    async fn add_data_points_records_ownership_before_the_vector_write() {
        use cognee_database::ops::graph_storage::{get_edges_by_dataset, get_nodes_by_dataset};
        use cognee_embedding::MockEmbeddingEngine;
        use cognee_vector::MockVectorDB;

        let dataset_id = Uuid::new_v4();
        let doc_id = Uuid::new_v4();
        let db = ledger_db(dataset_id).await;

        let vector = Arc::new(MockVectorDB::new());
        vector.set_index_error("vector store is down");

        let input = SummarizedData {
            chunks: vec![test_chunk(Uuid::new_v4(), doc_id, "Hello world")],
            documents: vec![test_document_with_metadata(doc_id, None)],
            entities: vec![],
            timestamps: vec![],
            edges: vec![],
            claimed_existing_edges: vec![],
            handoff: PersistHandoff::default(),
            producers: ArtifactProducers::default(),
            dynamic_graphs: vec![],
            summaries: vec![],
            dataset_id,
            user_id: Some(Uuid::new_v4()),
            tenant_id: None,
            failures: FailureReport::default(),
        };

        let result = add_data_points(
            &input,
            Arc::new(cognee_graph::MockGraphDB::new()),
            vector,
            Arc::new(MockEmbeddingEngine::new(8)),
            &db,
            Some(Uuid::new_v4()),
            &CognifyConfig::default(),
        )
        .await;

        assert!(result.is_err(), "the failing vector write must surface");

        let nodes = get_nodes_by_dataset(&db, dataset_id).await.expect("query");
        assert_eq!(
            nodes.len(),
            2,
            "the chunk and document rows survive the failed run"
        );
        let edges = get_edges_by_dataset(&db, dataset_id).await.expect("query");
        assert!(
            !edges.is_empty(),
            "the structural edges are claimed before they are written"
        );
        assert!(
            nodes.iter().all(|row| row.pipeline_run_id.is_some())
                && edges.iter().all(|row| row.pipeline_run_id.is_some()),
            "every row names the run that was writing it"
        );
    }

    /// The same claim at the *graph* seam, which the vector-seam test above
    /// does not reach: `add_data_points` writes chunks, summaries and entity
    /// types to the graph long before it touches the vector store, so a ledger
    /// write moved below the first `add_nodes` would still satisfy that test
    /// while leaving a run that died on the chunk write with nothing to sweep.
    /// The extraction stage's counterpart is
    /// `extract_graph_records_ownership_before_the_graph_write`.
    #[tokio::test]
    async fn add_data_points_records_ownership_before_the_graph_write() {
        use cognee_database::ops::graph_storage::{get_edges_by_dataset, get_nodes_by_dataset};
        use cognee_embedding::MockEmbeddingEngine;
        use cognee_vector::MockVectorDB;

        let dataset_id = Uuid::new_v4();
        let doc_id = Uuid::new_v4();
        let db = ledger_db(dataset_id).await;
        let run_id = Uuid::new_v4();

        let graph = Arc::new(cognee_graph::MockGraphDB::new());
        graph.set_add_nodes_error("graph is down");

        let input = SummarizedData {
            chunks: vec![test_chunk(Uuid::new_v4(), doc_id, "Hello world")],
            documents: vec![test_document_with_metadata(doc_id, None)],
            entities: vec![],
            timestamps: vec![],
            edges: vec![],
            claimed_existing_edges: vec![],
            handoff: PersistHandoff::default(),
            producers: ArtifactProducers::default(),
            dynamic_graphs: vec![],
            summaries: vec![],
            dataset_id,
            user_id: Some(Uuid::new_v4()),
            tenant_id: None,
            failures: FailureReport::default(),
        };

        let result = add_data_points(
            &input,
            Arc::clone(&graph) as Arc<dyn GraphDBTrait>,
            Arc::new(MockVectorDB::new()),
            Arc::new(MockEmbeddingEngine::new(8)),
            &db,
            Some(run_id),
            &CognifyConfig::default(),
        )
        .await;

        assert!(result.is_err(), "the failing graph write must surface");
        assert_eq!(graph.node_count(), 0, "no chunk reached the graph");

        let nodes = get_nodes_by_dataset(&db, dataset_id).await.expect("query");
        assert_eq!(
            nodes.len(),
            2,
            "the chunk and document rows survive the failed run"
        );
        let edges = get_edges_by_dataset(&db, dataset_id).await.expect("query");
        assert!(
            !edges.is_empty(),
            "the structural edges are claimed before they are written"
        );
        assert!(
            nodes.iter().all(|row| row.pipeline_run_id == Some(run_id))
                && edges.iter().all(|row| row.pipeline_run_id == Some(run_id)),
            "every row names the run that was writing it, so the sweep can find it"
        );
    }

    /// A runtime custom graph is claimed before its first graph write, and its
    /// field-edge rows carry what the delete path and the run sweep need to
    /// find the edge's `EdgeType` point again: the stamped `edge_text` in
    /// `attributes`, keyed and labelled on the field name as Python's
    /// `upsert_edges` keys a non-`contains` edge. A row holding only the bare
    /// field name resolves to the `"employees"` point, which cognify never
    /// writes, and leaves the real one behind on every delete.
    #[tokio::test]
    async fn add_data_points_records_custom_graph_ownership_before_the_graph_write() {
        use cognee_database::ops::graph_storage::{get_edges_by_dataset, get_nodes_by_dataset};
        use cognee_embedding::MockEmbeddingEngine;
        use cognee_vector::MockVectorDB;

        let dataset_id = Uuid::new_v4();
        let document_id = Uuid::new_v4();
        let chunk_id = Uuid::new_v4();
        let run_id = Uuid::new_v4();
        let graph = DynamicGraphSchema::compile(&json!({
            "$defs": {
                "Person": {
                    "title": "Person",
                    "type": "object",
                    "properties": {
                        "name": {"type": "string"},
                        "metadata": {"type": "object", "default": {
                            "index_fields": ["name"], "identity_fields": ["name"]
                        }}
                    },
                    "required": ["name"]
                }
            },
            "title": "Company",
            "type": "object",
            "properties": {
                "name": {"type": "string"},
                "employees": {"type": "array", "items": {"$ref": "#/$defs/Person"}},
                "metadata": {"type": "object", "default": {
                    "index_fields": ["name"], "identity_fields": ["name"]
                }}
            },
            "required": ["name", "employees"]
        }))
        .expect("schema compiles")
        .materialize(
            &json!({"name": "Acme", "employees": [{"name": "Alice"}]}),
            dataset_id,
        )
        .expect("answer materializes");
        let company_id = graph.root;
        let person_id = Uuid::new_v5(&Uuid::NAMESPACE_OID, b"Person:alice");
        let mut chunk = test_chunk(chunk_id, document_id, "Alice works at Acme");
        chunk.contains = vec![json!(company_id.to_string())];
        let input = SummarizedData {
            chunks: vec![chunk],
            documents: vec![test_document_with_metadata(document_id, None)],
            entities: vec![],
            timestamps: vec![],
            edges: vec![],
            claimed_existing_edges: vec![],
            handoff: PersistHandoff::default(),
            producers: ArtifactProducers::default(),
            dynamic_graphs: vec![AttributedDynamicGraph {
                graph,
                chunk_id,
                data_id: document_id,
            }],
            summaries: vec![],
            dataset_id,
            user_id: Some(Uuid::new_v4()),
            tenant_id: None,
            failures: FailureReport::default(),
        };
        let graph_db = Arc::new(cognee_graph::MockGraphDB::new());
        graph_db.set_add_nodes_error("graph is down");
        let db = ledger_db(dataset_id).await;

        let result = add_data_points(
            &input,
            Arc::clone(&graph_db) as Arc<dyn GraphDBTrait>,
            Arc::new(MockVectorDB::new()),
            Arc::new(MockEmbeddingEngine::new(8)),
            &db,
            Some(run_id),
            &CognifyConfig::default(),
        )
        .await;

        assert!(result.is_err(), "the failing graph write must surface");
        assert_eq!(graph_db.node_count(), 0, "nothing reached the graph");

        let nodes = get_nodes_by_dataset(&db, dataset_id).await.expect("query");
        for (slug, node_type) in [(company_id, "Company"), (person_id, "Person")] {
            let row = nodes
                .iter()
                .find(|row| row.slug == slug)
                .unwrap_or_else(|| panic!("a {node_type} ownership row"));
            assert_eq!(row.node_type, node_type);
            assert_eq!(row.data_id, document_id, "owned by its data item");
            assert_eq!(row.indexed_fields, json!(["name"]));
            assert_eq!(row.pipeline_run_id, Some(run_id));
        }

        let edges = get_edges_by_dataset(&db, dataset_id).await.expect("query");
        let field_row = edges
            .iter()
            .find(|row| row.source_node_id == company_id && row.destination_node_id == person_id)
            .expect("a field-edge ownership row");
        assert_eq!(field_row.data_id, document_id);
        assert_eq!(field_row.relationship_name, "employees");
        assert_eq!(field_row.label.as_deref(), Some("employees"));
        assert_eq!(field_row.pipeline_run_id, Some(run_id));
        let field_text = field_row
            .attributes
            .as_ref()
            .and_then(|attributes| attributes.get("edge_text"))
            .and_then(serde_json::Value::as_str);
        assert_eq!(field_text, Some("Acme employees Alice."));
        assert_eq!(
            EdgeType::retrieval_text(field_text, &field_row.relationship_name),
            "Acme employees Alice.",
            "the delete path re-derives the EdgeType point cognify writes"
        );

        let contains_row = edges
            .iter()
            .find(|row| {
                row.data_id == document_id
                    && row.source_node_id == chunk_id
                    && row.destination_node_id == company_id
            })
            .expect("an attributed contains row");
        assert_eq!(
            contains_row.relationship_name,
            "Alice works at Acme contains Acme."
        );
        assert_eq!(contains_row.label.as_deref(), Some("contains"));
        assert_eq!(
            contains_row
                .attributes
                .as_ref()
                .and_then(|attributes| attributes.get("edge_text")),
            Some(&json!("Alice works at Acme contains Acme."))
        );
    }

    /// Structural edges leave `add_data_points` carrying the `edge_text`
    /// Python's `ensure_default_edge_properties` gives them — in the graph and
    /// in the ledger rows alike, since the delete path derives `EdgeType` ids
    /// from the latter — and each sentence gets an `EdgeType` row. The
    /// `Entity_name` row carries the entity's description.
    #[tokio::test]
    async fn add_data_points_stamps_structural_edge_text_and_indexes_it() {
        use cognee_database::ops::graph_storage::get_edges_by_dataset;
        use cognee_embedding::MockEmbeddingEngine;
        use cognee_vector::MockVectorDB;

        let dataset_id = Uuid::new_v4();
        let doc_id = Uuid::new_v4();
        let db = ledger_db(dataset_id).await;
        let graph = Arc::new(cognee_graph::MockGraphDB::new());
        let vector = Arc::new(MockVectorDB::new());

        let entity_type = EntityType::from_node_type("Person", Some(dataset_id));
        let entity = Entity::from_node(
            "alice_1",
            "Alice",
            "A curious girl.",
            entity_type.base.id,
            None,
        );
        let (entity_id, name, type_name) = (
            entity.base.id,
            entity.name.clone(),
            entity_type.name.clone(),
        );
        let mut chunk = test_chunk(Uuid::new_v4(), doc_id, "Alice   sat by\nthe March Hare.");
        chunk.contains = vec![json!(entity_id.to_string())];
        let input = SummarizedData {
            chunks: vec![chunk],
            documents: vec![test_document_with_metadata(doc_id, None)],
            entities: vec![GraphNodePair::new(entity, Some(entity_type))],
            timestamps: vec![],
            edges: vec![],
            claimed_existing_edges: vec![],
            handoff: PersistHandoff::default(),
            producers: ArtifactProducers::default(),
            dynamic_graphs: vec![],
            summaries: vec![],
            dataset_id,
            user_id: Some(Uuid::new_v4()),
            tenant_id: None,
            failures: FailureReport::default(),
        };

        let result = add_data_points(
            &input,
            Arc::clone(&graph) as Arc<dyn GraphDBTrait>,
            Arc::clone(&vector) as Arc<dyn VectorDB>,
            Arc::new(MockEmbeddingEngine::new(8)),
            &db,
            Some(Uuid::new_v4()),
            &CognifyConfig::default(),
        )
        .await
        .expect("add_data_points must succeed");

        let expected = HashMap::from([
            (
                "contains",
                format!("Document chunk mentions {name}: A curious girl."),
            ),
            (
                "is_part_of",
                "Alice sat by the March Hare. is part of test.txt.".to_string(),
            ),
            ("is_a", format!("{name} is a {type_name}.")),
        ]);

        let (_, graph_edges) = graph.get_graph_data().await.expect("graph data");
        let ledger_edges = get_edges_by_dataset(&db, dataset_id).await.expect("query");
        for (relationship, text) in &expected {
            let graph_text = graph_edges
                .iter()
                .find(|edge| edge.2 == *relationship)
                .and_then(|edge| edge.3.get("edge_text"))
                .and_then(serde_json::Value::as_str);
            assert_eq!(graph_text, Some(text.as_str()), "graph {relationship}");

            // A `contains` row is keyed on its text, the bare name moving to
            // `label` (Python `upsert_edges`); the others keep the name.
            let row = ledger_edges
                .iter()
                .find(|row| {
                    row.relationship_name == *relationship
                        || row.label.as_deref() == Some(*relationship)
                })
                .expect("a ledger row per structural edge");
            let keyed_on = if *relationship == "contains" {
                text.as_str()
            } else {
                relationship
            };
            assert_eq!(row.relationship_name, keyed_on, "ledger key {relationship}");
            let ledger_text = row
                .attributes
                .as_ref()
                .and_then(|attributes| attributes.get("edge_text"))
                .and_then(serde_json::Value::as_str);
            assert_eq!(ledger_text, Some(text.as_str()), "ledger {relationship}");

            assert!(
                result
                    .edge_types
                    .iter()
                    .any(|edge_type| edge_type.relationship_name == *text),
                "no EdgeType row for {text:?}"
            );
        }

        // The Entity_name row is Python's `IndexSchema` row: the name as
        // `text`, and no description (SDK-1039, D1).
        let payload = vector
            .get_payload("Entity", "name", entity_id)
            .expect("Entity_name row");
        assert!(!payload.contains_key("description"), "{payload:?}");
    }

    /// A semantic edge's ledger row must hash the *sanitized* relationship
    /// text. NUL bytes are stripped on the way into Postgres, so an id derived
    /// from the raw text would key the edge on text no store holds and the
    /// sweep would miss it. `provenance_edge_ids_derive_from_sanitized_text`
    /// pins the formula; this pins the *call site* — that the rows
    /// `add_data_points` really writes went through `sanitize_string` before
    /// the hash saw them.
    #[tokio::test]
    async fn semantic_edge_rows_hash_sanitized_relationship_names() {
        use cognee_database::ops::graph_storage::get_edges_by_dataset;
        use cognee_embedding::MockEmbeddingEngine;
        use cognee_vector::MockVectorDB;

        let dataset_id = Uuid::new_v4();
        let doc_id = Uuid::new_v4();
        let user_id = Uuid::new_v4();
        let db = ledger_db(dataset_id).await;
        let dirty = "work\u{0}s_at";
        let clean = "works_at";

        let source = Uuid::new_v4();
        let target = Uuid::new_v4();

        let input = SummarizedData {
            chunks: vec![test_chunk(Uuid::new_v4(), doc_id, "Alice works at Acme.")],
            documents: vec![test_document_with_metadata(doc_id, None)],
            entities: vec![],
            timestamps: vec![],
            edges: vec![GraphEdgePair::new(source, target, dirty)],
            claimed_existing_edges: vec![],
            handoff: PersistHandoff::default(),
            producers: ArtifactProducers::default(),
            dynamic_graphs: vec![],
            summaries: vec![],
            dataset_id,
            user_id: Some(user_id),
            tenant_id: None,
            failures: FailureReport::default(),
        };

        add_data_points(
            &input,
            Arc::new(cognee_graph::MockGraphDB::new()),
            Arc::new(MockVectorDB::new()),
            Arc::new(MockEmbeddingEngine::new(8)),
            &db,
            None,
            &CognifyConfig::default(),
        )
        .await
        .expect("add_data_points must succeed");

        let edges = get_edges_by_dataset(&db, dataset_id).await.expect("query");
        let row = edges
            .iter()
            .find(|row| row.source_node_id == source && row.destination_node_id == target)
            .expect("the semantic edge is claimed");
        assert_eq!(
            row.relationship_name, clean,
            "the stored text is the sanitized one"
        );
        assert_eq!(
            row.id,
            provenance_edge_id(
                None,
                user_id,
                dataset_id,
                row.data_id,
                source,
                clean,
                target,
            ),
            "the row id is derived from the sanitized text"
        );
        assert_eq!(
            row.slug,
            triplet_slug(source, clean, target),
            "and so is the slug the sweep correlates on"
        );
        // The load-bearing half: stripping the NUL actually changes the hash,
        // so hashing the raw text could not slip through as a no-op.
        assert_ne!(
            row.id,
            provenance_edge_id(
                None,
                user_id,
                dataset_id,
                row.data_id,
                source,
                dirty,
                target
            ),
        );
    }

    /// The extraction stage and `add_data_points` write overlapping rows. The
    /// second write must not re-attribute an artifact the first already
    /// claimed — `pipeline_run_id` is deliberately absent from the upsert's
    /// `ON CONFLICT` update list, and this is where that matters.
    #[tokio::test]
    async fn add_data_points_does_not_steal_the_extraction_stages_run_id() {
        use cognee_database::ops::graph_storage::get_nodes_by_dataset;
        use cognee_embedding::MockEmbeddingEngine;
        use cognee_vector::MockVectorDB;

        let dataset_id = Uuid::new_v4();
        let db = ledger_db(dataset_id).await;
        let graph: Arc<dyn GraphDBTrait> = Arc::new(cognee_graph::MockGraphDB::new());
        let extraction_run = Uuid::new_v4();
        let later_run = Uuid::new_v4();

        let input = ownership_input(dataset_id, Uuid::new_v4(), Some(Uuid::new_v4()));
        let graph_data = run_extraction(&input, Arc::clone(&graph), &db, Some(extraction_run))
            .await
            .expect("extraction must succeed");

        let entity_ids: Vec<Uuid> = graph_data
            .entities
            .iter()
            .map(|pair| pair.entity.base.id)
            .collect();
        assert!(!entity_ids.is_empty());

        let summarized = SummarizedData {
            chunks: graph_data.chunks,
            documents: graph_data.documents,
            entities: graph_data.entities,
            timestamps: graph_data.timestamps,
            edges: graph_data.edges,
            claimed_existing_edges: vec![],
            handoff: PersistHandoff::default(),
            producers: graph_data.producers,
            dynamic_graphs: graph_data.dynamic_graphs,
            summaries: vec![],
            dataset_id,
            user_id: input.user_id,
            tenant_id: None,
            failures: FailureReport::default(),
        };

        add_data_points(
            &summarized,
            graph,
            Arc::new(MockVectorDB::new()),
            Arc::new(MockEmbeddingEngine::new(8)),
            &db,
            Some(later_run),
            &CognifyConfig::default(),
        )
        .await
        .expect("add_data_points must succeed");

        let nodes = get_nodes_by_dataset(&db, dataset_id).await.expect("query");
        for row in nodes.iter().filter(|row| entity_ids.contains(&row.slug)) {
            assert_eq!(
                row.pipeline_run_id,
                Some(extraction_run),
                "the entity keeps the run that created it, not the one that rewrote its row"
            );
        }
        // The rows only `add_data_points` writes carry its own run.
        assert!(
            nodes
                .iter()
                .any(|row| row.pipeline_run_id == Some(later_run)),
            "the chunk / document / EntityType rows name the later run"
        );
    }

    // ── Extraction-stage failure collection and the abort partition ──────

    /// Three single-chunk files A, B, C, of which B's chunk text carries the
    /// marker that makes the mock LLM fail.
    fn three_chunk_files(dataset_id: Uuid) -> (ExtractedChunks, Uuid, Uuid, Uuid) {
        let ids: Vec<Uuid> = (0..3).map(|_| Uuid::new_v4()).collect();
        let texts = ["Alice works at Acme.", "Bob FAILMARKER.", "Carol at Acme."];
        let chunks = ids
            .iter()
            .zip(texts)
            .map(|(doc_id, text)| test_chunk(Uuid::new_v4(), *doc_id, text))
            .collect();
        let documents = ids
            .iter()
            .map(|doc_id| test_document_with_metadata(*doc_id, None))
            .collect();
        (
            ExtractedChunks {
                chunks,
                documents,
                dataset_id,
                user_id: Some(Uuid::new_v4()),
                tenant_id: None,
                failures: FailureReport::default(),
            },
            ids[0],
            ids[1],
            ids[2],
        )
    }

    /// One extraction call in flight at a time, so the calls run in file
    /// order and a FailFast stop falls exactly between files.
    fn one_call_at_a_time(config: CognifyConfig) -> CognifyConfig {
        config.with_max_parallel_extractions(1)
    }

    async fn run_extraction_with_config(
        input: &ExtractedChunks,
        graph: Arc<dyn GraphDBTrait>,
        db: &dyn RelationalDb,
        config: &CognifyConfig,
    ) -> Result<ExtractedGraphData, CognifyError> {
        use cognee_ontology::NoOpOntologyResolver;
        use cognee_test_utils::MockLlm;

        extract_graph_from_data(
            input,
            Arc::new(
                MockLlm::new(vec![ownership_canned_graph(); 8])
                    .with_failing_markers(vec!["FAILMARKER".to_string()]),
            ),
            graph,
            Arc::new(NoOpOntologyResolver::new()),
            db,
            Some(Uuid::new_v4()),
            config,
            None,
            None,
        )
        .await
    }

    /// `RunToEnd` records the failing chunk and extracts the rest.
    #[tokio::test]
    async fn extraction_failure_is_collected_under_run_to_end() {
        let dataset_id = Uuid::new_v4();
        let db = ledger_db(dataset_id).await;
        let graph: Arc<dyn GraphDBTrait> = Arc::new(cognee_graph::MockGraphDB::new());
        let (input, _a, b, _c) = three_chunk_files(dataset_id);

        let config =
            one_call_at_a_time(CognifyConfig::default().with_failure_stop(FailureStop::RunToEnd));
        let result = run_extraction_with_config(&input, graph, &db, &config)
            .await
            .expect("RunToEnd collects rather than propagates");

        assert!(
            !result.entities.is_empty(),
            "A and C still produced entities"
        );
        assert_eq!(result.failures.entries().len(), 1);
        let entry = &result.failures.entries()[0];
        assert_eq!(entry.stage, FailureStage::GraphExtraction);
        assert_eq!(entry.data_id, b);
        assert!(
            entry.chunk_id.is_some(),
            "graph extraction fails at chunk granularity"
        );
        assert_eq!(
            result
                .failures
                .failed_items()
                .iter()
                .copied()
                .collect::<Vec<_>>(),
            [b]
        );
    }

    /// `FailFast` must stop *scheduling* work, not merely stop reporting it.
    ///
    /// The abort partition reads which chunks were skipped, so a stop flag
    /// that is never checked changes no other assertion in the suite — the
    /// axis's whole promise (stop spending) would go unpinned. This counts LLM
    /// calls instead of outcomes.
    #[tokio::test]
    async fn failfast_stops_dispatching_after_the_failing_call() {
        use cognee_ontology::NoOpOntologyResolver;
        use cognee_test_utils::MockLlm;

        let dataset_id = Uuid::new_v4();
        let db = ledger_db(dataset_id).await;
        let graph = Arc::new(cognee_graph::MockGraphDB::new());
        // Three one-chunk files, one call at a time; the SECOND one poisons.
        let (input, _a, _b, _c) = three_chunk_files(dataset_id);

        let llm = Arc::new(
            MockLlm::new(vec![ownership_canned_graph(); 8])
                .with_failing_markers(vec!["FAILMARKER".to_string()]),
        );
        let config = one_call_at_a_time(
            CognifyConfig::default().with_rollback_scope(RollbackScope::FailedItems),
        );

        let _ = extract_graph_from_data(
            &input,
            llm.clone(),
            graph,
            Arc::new(NoOpOntologyResolver::new()),
            &db,
            Some(Uuid::new_v4()),
            &config,
            None,
            None,
        )
        .await;

        assert_eq!(
            llm.structured_calls(),
            2,
            "FailFast must dispatch the failing call and then stop: file C's \
             chunk should never reach the LLM. Seeing 3 means the stream ran \
             on and only the bookkeeping stopped."
        );
    }

    /// The headline test for the abort-time partition: at the moment of the
    /// first failure *nothing* has been persisted, so keeping the other files'
    /// results is not a matter of not-deleting — the stage has to deliberately
    /// persist the finished work before it stops. Only the complete file's
    /// artifacts and ownership rows exist afterwards.
    #[tokio::test]
    async fn extraction_abort_persists_only_complete_files() {
        use cognee_database::ops::graph_storage::{get_edges_by_dataset, get_nodes_by_dataset};

        let dataset_id = Uuid::new_v4();
        let db = ledger_db(dataset_id).await;
        let graph = Arc::new(cognee_graph::MockGraphDB::new());
        let (input, a, b, c) = three_chunk_files(dataset_id);

        let config = one_call_at_a_time(
            CognifyConfig::default().with_rollback_scope(RollbackScope::FailedItems),
        );
        let result = run_extraction_with_config(&input, graph.clone(), &db, &config)
            .await
            .expect("FailedItems keeps the complete files");

        assert_eq!(
            result
                .documents
                .iter()
                .map(|d| d.base.id)
                .collect::<Vec<_>>(),
            [a],
            "only A is complete"
        );
        assert!(result.chunks.iter().all(|chunk| chunk.document_id == a));
        assert_eq!(
            result
                .failures
                .failed_items()
                .iter()
                .copied()
                .collect::<Vec<_>>(),
            [b]
        );
        assert_eq!(
            result
                .failures
                .unreached_items()
                .iter()
                .copied()
                .collect::<Vec<_>>(),
            [c],
            "C's chunk was never dispatched"
        );

        // I1 still holds for what was written: every artifact has a row.
        let nodes = get_nodes_by_dataset(&db, dataset_id).await.expect("query");
        assert!(!nodes.is_empty(), "A's artifacts were persisted");
        let edges = get_edges_by_dataset(&db, dataset_id).await.expect("query");
        assert!(!edges.is_empty());
        // …and nothing of B or C reached either store.
        for row in &nodes {
            assert_ne!(row.data_id, b, "B owns no artifact");
            assert_ne!(row.data_id, c, "C owns no artifact");
        }
        for row in &edges {
            assert_ne!(row.data_id, b);
            assert_ne!(row.data_id, c);
        }
    }

    /// The same abort under the default `WholeRun` scope persists *nothing* —
    /// the partition must not run on the fatal path.
    #[tokio::test]
    async fn extraction_abort_persists_nothing_under_whole_run() {
        use cognee_database::ops::graph_storage::get_nodes_by_dataset;

        let dataset_id = Uuid::new_v4();
        let db = ledger_db(dataset_id).await;
        let graph = Arc::new(cognee_graph::MockGraphDB::new());
        let (input, _a, b, c) = three_chunk_files(dataset_id);

        let config = one_call_at_a_time(
            CognifyConfig::default().with_rollback_scope(RollbackScope::WholeRun),
        );
        let err = run_extraction_with_config(&input, graph.clone(), &db, &config)
            .await
            .expect_err("the default scope still aborts the run");

        let CognifyError::RunFailed { report } = err else {
            panic!("expected RunFailed, got: {err:?}");
        };
        assert_eq!(
            report.failed_items().iter().copied().collect::<Vec<_>>(),
            [b]
        );
        assert_eq!(
            report.unreached_items().iter().copied().collect::<Vec<_>>(),
            [c]
        );

        assert_eq!(graph.node_count(), 0, "no artifact reached the graph");
        let nodes = get_nodes_by_dataset(&db, dataset_id).await.expect("query");
        assert!(nodes.is_empty(), "and no ownership row was written");
    }

    /// A FailFast stop cancels nothing in flight: every call already
    /// dispatched is collected, so the abort reports every failure among them,
    /// not only the first to come back.
    #[tokio::test]
    async fn extraction_reports_every_failure_already_in_flight() {
        let dataset_id = Uuid::new_v4();
        let db = ledger_db(dataset_id).await;
        let graph: Arc<dyn GraphDBTrait> = Arc::new(cognee_graph::MockGraphDB::new());

        let doc_ids: Vec<Uuid> = (0..4).map(|_| Uuid::new_v4()).collect();
        let texts = [
            "Alice works at Acme.",
            "Bob FAILMARKER.",
            "Carol at Acme.",
            "Dave FAILMARKER.",
        ];
        let input = ExtractedChunks {
            chunks: doc_ids
                .iter()
                .zip(texts)
                .map(|(doc_id, text)| test_chunk(Uuid::new_v4(), *doc_id, text))
                .collect(),
            documents: doc_ids
                .iter()
                .map(|doc_id| test_document_with_metadata(*doc_id, None))
                .collect(),
            dataset_id,
            user_id: Some(Uuid::new_v4()),
            tenant_id: None,
            failures: FailureReport::default(),
        };

        // All four chunks in flight at once (the default cap is far above 4).
        let config = CognifyConfig::default().with_rollback_scope(RollbackScope::WholeRun);
        let err = run_extraction_with_config(&input, graph, &db, &config)
            .await
            .expect_err("default scope aborts");
        let CognifyError::RunFailed { report } = err else {
            panic!("expected RunFailed");
        };
        assert_eq!(
            report.entries().len(),
            2,
            "both failing chunks in flight are reported, not just the first"
        );
        assert_eq!(report.failed_items().len(), 2);
    }

    // ── One continuous extraction stream (SDK-1694 O3) ───────────────────

    /// An LLM for the dispatch tests. Its answer, failure and timing are picked
    /// by markers in the chunk text, so the outcome does not depend on which
    /// call happens to be served first:
    ///
    /// * a call whose text contains `HOLDMARKER` waits until a call containing
    ///   `RELEASEMARKER` or `FAILMARKER` has returned, then a little longer.
    ///   It gives up after [`GatedLlm::HOLD_LIMIT`], so a stage that never
    ///   dispatches the releasing call fails its test instead of hanging;
    /// * a call containing `FAILMARKER` fails;
    /// * the answer is the first of `answers` whose marker the text contains,
    ///   else `default_answer`.
    ///
    /// It logs when each call starts and returns, and the peak number of calls
    /// in flight.
    struct GatedLlm {
        answers: Vec<(&'static str, String)>,
        default_answer: String,
        released: tokio::sync::Semaphore,
        in_flight: std::sync::atomic::AtomicUsize,
        peak: std::sync::atomic::AtomicUsize,
        events: std::sync::Mutex<Vec<(&'static str, String)>>,
    }

    impl GatedLlm {
        const HOLD_LIMIT: std::time::Duration = std::time::Duration::from_secs(5);

        fn new(default_answer: String) -> Self {
            Self {
                answers: Vec::new(),
                default_answer,
                released: tokio::sync::Semaphore::new(0),
                in_flight: std::sync::atomic::AtomicUsize::new(0),
                peak: std::sync::atomic::AtomicUsize::new(0),
                events: std::sync::Mutex::new(Vec::new()),
            }
        }

        fn with_answer(mut self, marker: &'static str, answer: String) -> Self {
            self.answers.push((marker, answer));
            self
        }

        /// Where in the log the first `kind` ("start" or "end") event of a
        /// call whose text contains `marker` sits.
        fn event(&self, kind: &str, marker: &str) -> Option<usize> {
            self.events
                .lock()
                .expect("lock poison is unrecoverable")
                .iter()
                .position(|(k, text)| *k == kind && text.contains(marker))
        }

        fn started(&self) -> Vec<String> {
            self.events
                .lock()
                .expect("lock poison is unrecoverable")
                .iter()
                .filter(|(kind, _)| *kind == "start")
                .map(|(_, text)| text.clone())
                .collect()
        }

        fn peak(&self) -> usize {
            self.peak.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    #[async_trait::async_trait]
    impl Llm for GatedLlm {
        async fn generate(
            &self,
            _messages: Vec<Message>,
            _options: Option<GenerationOptions>,
        ) -> cognee_llm::LlmResult<cognee_llm::GenerationResponse> {
            unreachable!("graph extraction uses structured output")
        }

        async fn create_structured_output_with_messages_raw(
            &self,
            messages: Vec<Message>,
            _json_schema: &serde_json::Value,
            _options: Option<GenerationOptions>,
        ) -> cognee_llm::LlmResult<serde_json::Value> {
            use std::sync::atomic::Ordering;

            // The chunk text is the user message; the prompt carries no marker.
            let text = messages
                .iter()
                .rfind(|message| message.role == MessageRole::User)
                .map(|message| message.content.clone())
                .unwrap_or_default();
            self.events
                .lock()
                .expect("lock poison is unrecoverable")
                .push(("start", text.clone()));
            let now = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
            self.peak.fetch_max(now, Ordering::SeqCst);

            if text.contains("HOLDMARKER") {
                if let Ok(Ok(permit)) =
                    tokio::time::timeout(Self::HOLD_LIMIT, self.released.acquire()).await
                {
                    permit.forget();
                }
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            } else {
                // Long enough for the calls dispatched together to overlap.
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }

            let outcome = if text.contains("FAILMARKER") {
                Err(cognee_llm::LlmError::ApiError(
                    "GatedLlm: simulated failure".to_string(),
                ))
            } else {
                let answer = self
                    .answers
                    .iter()
                    .find(|(marker, _)| text.contains(marker))
                    .map_or(&self.default_answer, |(_, answer)| answer);
                Ok(serde_json::from_str(answer).expect("canned answers are JSON"))
            };

            self.in_flight.fetch_sub(1, Ordering::SeqCst);
            self.events
                .lock()
                .expect("lock poison is unrecoverable")
                .push(("end", text.clone()));
            if text.contains("RELEASEMARKER") || text.contains("FAILMARKER") {
                self.released.add_permits(1_000);
            }
            outcome
        }

        fn model(&self) -> &str {
            "gated-llm"
        }
    }

    /// `(document, text)` pairs as one extraction input, chunks in that order.
    fn gated_input(dataset_id: Uuid, chunks: &[(Uuid, &str)]) -> ExtractedChunks {
        let mut documents: Vec<Uuid> = Vec::new();
        for (doc_id, _) in chunks {
            if !documents.contains(doc_id) {
                documents.push(*doc_id);
            }
        }
        ExtractedChunks {
            chunks: chunks
                .iter()
                .map(|(doc_id, text)| test_chunk(Uuid::new_v4(), *doc_id, text))
                .collect(),
            documents: documents
                .iter()
                .map(|doc_id| test_document_with_metadata(*doc_id, None))
                .collect(),
            dataset_id,
            user_id: Some(Uuid::new_v4()),
            tenant_id: None,
            failures: FailureReport::default(),
        }
    }

    /// Six chunks of one document, the first one slow and the last one, past
    /// two `chunks_per_batch` boundaries, the one that lets it return.
    fn six_chunks_held_by_the_last(dataset_id: Uuid) -> ExtractedChunks {
        let doc = Uuid::new_v4();
        gated_input(
            dataset_id,
            &[
                (doc, "Chunk zero HOLDMARKER."),
                (doc, "Chunk one."),
                (doc, "Chunk two."),
                (doc, "Chunk three."),
                (doc, "Chunk four."),
                (doc, "Chunk five RELEASEMARKER."),
            ],
        )
    }

    /// Two calls in flight, two chunks per block: the old batch loop could not
    /// start chunk 5 until chunk 0 had returned.
    fn no_barrier_config(config: CognifyConfig) -> CognifyConfig {
        config
            .with_chunks_per_batch(2)
            .with_max_parallel_extractions(2)
    }

    async fn extract_with(
        input: &ExtractedChunks,
        llm: Arc<dyn Llm>,
        db: &dyn RelationalDb,
        config: &CognifyConfig,
    ) -> Result<ExtractedGraphData, CognifyError> {
        use cognee_ontology::NoOpOntologyResolver;

        extract_graph_from_data(
            input,
            llm,
            Arc::new(cognee_graph::MockGraphDB::new()),
            Arc::new(NoOpOntologyResolver::new()),
            db,
            Some(Uuid::new_v4()),
            config,
            None,
            None,
        )
        .await
    }

    /// Ticket test 8: a chunk past a `chunks_per_batch` boundary is dispatched
    /// while a slow chunk before the boundary is still in flight, and the
    /// in-flight cap still holds.
    #[tokio::test]
    async fn a_slow_chunk_does_not_hold_back_chunks_past_the_batch_boundary() {
        let dataset_id = Uuid::new_v4();
        let db = ledger_db(dataset_id).await;
        let input = six_chunks_held_by_the_last(dataset_id);
        let llm = Arc::new(GatedLlm::new(ownership_canned_graph()));

        let result = extract_with(
            &input,
            llm.clone(),
            &db,
            &no_barrier_config(CognifyConfig::default()),
        )
        .await
        .expect("nothing fails");

        let release_started = llm.event("start", "RELEASEMARKER").expect("chunk 5 ran");
        let hold_returned = llm.event("end", "HOLDMARKER").expect("chunk 0 ran");
        assert!(
            release_started < hold_returned,
            "chunk 5 must be dispatched before slow chunk 0 returns"
        );
        assert_eq!(llm.started().len(), 6);
        assert_eq!(llm.peak(), 2, "two calls in flight, never more");
        assert_eq!(result.failures.total(), 0);
        assert!(!result.entities.is_empty());
    }

    /// Ticket test 8 on the runtime custom-schema path.
    #[tokio::test]
    async fn custom_extraction_does_not_hold_back_chunks_past_the_batch_boundary() {
        let input = six_chunks_held_by_the_last(Uuid::new_v4());
        let llm = Arc::new(GatedLlm::new(custom_person_answer()));
        let config =
            no_barrier_config(CognifyConfig::default().with_graph_schema(custom_person_schema()));

        let extracted = extract_dynamic_graphs_from_data(&input, llm.clone(), &config)
            .await
            .expect("nothing fails");

        let release_started = llm.event("start", "RELEASEMARKER").expect("chunk 5 ran");
        let hold_returned = llm.event("end", "HOLDMARKER").expect("chunk 0 ran");
        assert!(
            release_started < hold_returned,
            "chunk 5 must be dispatched before slow chunk 0 returns"
        );
        assert_eq!(llm.started().len(), 6);
        assert_eq!(llm.peak(), 2, "two calls in flight, never more");
        assert_eq!(
            extracted
                .graphs
                .iter()
                .map(|graph| graph.chunk_id)
                .collect::<Vec<_>>(),
            input
                .chunks
                .iter()
                .map(|chunk| chunk.base.id)
                .collect::<Vec<_>>(),
            "the graphs come back in chunk order"
        );
    }

    /// Five chunks, three calls in flight. C's chunk and A's first chunk are
    /// slow; B's fails while they are in flight. A's second chunk and D's are
    /// never dispatched.
    fn failure_while_others_are_in_flight(dataset_id: Uuid) -> (ExtractedChunks, [Uuid; 4]) {
        let [a, b, c, d] = [(); 4].map(|()| Uuid::new_v4());
        let input = gated_input(
            dataset_id,
            &[
                (c, "Carol works at Acme. HOLDMARKER"),
                (a, "Alice works at Acme. HOLDMARKER"),
                (b, "Bob FAILMARKER."),
                (a, "Alice again."),
                (d, "Dave works at Acme."),
            ],
        );
        (input, [a, b, c, d])
    }

    /// Fail-fast on the stream: nothing is dispatched after the failure, the
    /// calls already in flight are collected, the documents of undispatched
    /// chunks are unreached — A among them, although its first chunk
    /// succeeded — and under `FailedItems` the complete document is persisted.
    #[tokio::test]
    async fn failfast_stops_the_stream_and_keeps_the_complete_documents() {
        use cognee_database::ops::graph_storage::get_nodes_by_dataset;

        let dataset_id = Uuid::new_v4();
        let db = ledger_db(dataset_id).await;
        let (input, [a, b, c, d]) = failure_while_others_are_in_flight(dataset_id);
        let llm = Arc::new(GatedLlm::new(ownership_canned_graph()));
        let config = CognifyConfig::default()
            .with_max_parallel_extractions(3)
            .with_rollback_scope(RollbackScope::FailedItems);

        let result = extract_with(&input, llm.clone(), &db, &config)
            .await
            .expect("FailedItems keeps the complete documents");

        assert_eq!(
            llm.started(),
            [
                "Carol works at Acme. HOLDMARKER",
                "Alice works at Acme. HOLDMARKER",
                "Bob FAILMARKER."
            ],
            "nothing is dispatched after the failure"
        );
        assert!(
            llm.event("end", "Carol").is_some() && llm.event("end", "Alice").is_some(),
            "the calls in flight at the failure finish and are collected"
        );
        assert_eq!(
            result
                .failures
                .failed_items()
                .iter()
                .copied()
                .collect::<Vec<_>>(),
            [b]
        );
        assert_eq!(
            result.failures.unreached_items(),
            &[a, d].into_iter().collect(),
            "A's second chunk and D's chunk were never dispatched"
        );
        assert_eq!(
            result
                .documents
                .iter()
                .map(|document| document.base.id)
                .collect::<Vec<_>>(),
            [c],
            "only C is complete"
        );
        let nodes = get_nodes_by_dataset(&db, dataset_id).await.expect("query");
        assert!(!nodes.is_empty(), "C's artifacts were persisted");
        // The EntityType nil-`data_id` row is the delete guard every type
        // carries (see `entity_type_provenance_rows`), not a document's.
        assert!(
            nodes
                .iter()
                .all(|row| row.data_id == c
                    || (row.data_id.is_nil() && row.node_type == "EntityType")),
            "nothing of A, B or D was persisted"
        );
    }

    /// The same stop on the runtime custom-schema path.
    #[tokio::test]
    async fn custom_extraction_failfast_stops_the_stream() {
        let (input, [a, b, c, d]) = failure_while_others_are_in_flight(Uuid::new_v4());
        let llm = Arc::new(GatedLlm::new(custom_person_answer()));
        let config = CognifyConfig::default()
            .with_graph_schema(custom_person_schema())
            .with_max_parallel_extractions(3)
            .with_rollback_scope(RollbackScope::FailedItems);

        let extracted = extract_dynamic_graphs_from_data(&input, llm.clone(), &config)
            .await
            .expect("FailedItems keeps the complete documents");

        assert_eq!(
            llm.started().len(),
            3,
            "nothing is dispatched after the failure"
        );
        assert!(llm.event("start", "Dave").is_none());
        assert_eq!(
            extracted
                .failures
                .failed_items()
                .iter()
                .copied()
                .collect::<Vec<_>>(),
            [b]
        );
        assert_eq!(
            extracted.failures.unreached_items(),
            &[a, d].into_iter().collect()
        );
        assert_eq!(
            extracted
                .graphs
                .iter()
                .map(|graph| graph.data_id)
                .collect::<Vec<_>>(),
            [c],
            "only the complete document's graph survives"
        );
    }

    /// Graph building sees the results in chunk order, not completion order:
    /// chunk 1 returns before chunk 0, both type `Apple` differently, and the
    /// block keeps chunk 0's type and description.
    #[tokio::test]
    async fn the_first_type_in_chunk_order_wins_whatever_returns_first() {
        let dataset_id = Uuid::new_v4();
        let db = ledger_db(dataset_id).await;
        let doc = Uuid::new_v4();
        let input = gated_input(
            dataset_id,
            &[
                (doc, "Apple the company. HOLDMARKER"),
                (doc, "Apple the fruit. RELEASEMARKER"),
            ],
        );
        let apple = |kind: &str, description: &str| {
            json!({
                "nodes": [{"id": "apple", "name": "Apple", "type": kind, "description": description}],
                "edges": []
            })
            .to_string()
        };
        let llm = Arc::new(
            GatedLlm::new(String::new())
                .with_answer("company", apple("Company", "The company."))
                .with_answer("fruit", apple("Fruit", "The fruit.")),
        );

        let result = extract_with(
            &input,
            llm.clone(),
            &db,
            &CognifyConfig::default().with_max_parallel_extractions(2),
        )
        .await
        .expect("nothing fails");

        assert!(
            llm.event("end", "RELEASEMARKER") < llm.event("end", "HOLDMARKER"),
            "chunk 1 returned first"
        );
        let [pair] = result.entities.as_slice() else {
            panic!("one Apple entity, got {}", result.entities.len());
        };
        assert_eq!(
            pair.entity_type
                .as_ref()
                .map(|entity_type| entity_type.name.to_lowercase()),
            Some("company".to_string()),
            "chunk 0 declared Apple first"
        );
        assert!(
            pair.extra_entity_types.is_empty(),
            "within one block the later type is dropped"
        );
        assert_eq!(pair.entity.description, "The company.");
    }

    /// The documented step-pending state: under `RunToEnd` the extraction
    /// stage does not filter, so the failed file's chunk and `Document` are
    /// persisted with ownership rows and stay there until the sweep lands.
    /// Asserted explicitly rather than pretended away.
    #[tokio::test]
    async fn extraction_persists_everything_under_run_to_end() {
        let dataset_id = Uuid::new_v4();
        let db = ledger_db(dataset_id).await;
        let graph: Arc<dyn GraphDBTrait> = Arc::new(cognee_graph::MockGraphDB::new());
        let (input, _a, b, c) = three_chunk_files(dataset_id);

        let config = one_call_at_a_time(
            CognifyConfig::default()
                .with_failure_stop(FailureStop::RunToEnd)
                .with_rollback_scope(RollbackScope::FailedItems),
        );
        let result = run_extraction_with_config(&input, graph, &db, &config)
            .await
            .expect("RunToEnd below the ratio still returns Ok from this stage");

        assert_eq!(
            result.documents.len(),
            3,
            "the failed file's Document is still carried forward"
        );
        assert!(
            result.chunks.iter().any(|chunk| chunk.document_id == b),
            "and so is its chunk — the sweep is what removes them"
        );
        assert!(result.chunks.iter().any(|chunk| chunk.document_id == c));
    }

    /// The end-of-run gate errors the run on a failed item under every scope,
    /// `FailedItems` included and below the ratio threshold, as Python errors
    /// whenever a data item errored (SDK-1694 O5b review); what `FailedItems`
    /// changes is the rollback, which keeps the completed documents.
    #[tokio::test]
    async fn fatality_gate_defers_to_the_policy() {
        use cognee_core::TypedTask;
        use cognee_embedding::MockEmbeddingEngine;
        use cognee_test_utils::test_task_context;
        use cognee_vector::MockVectorDB;

        let (_, ctx, db) = test_task_context().await;
        let dataset_id = Uuid::new_v4();
        seed_dataset(&db, dataset_id).await;

        let doc_id = Uuid::new_v4();
        // One failed chunk out of 60 — under the 5 % default threshold — with
        // three other items surviving.
        let mut failures = FailureReport::default();
        failures.note_totals(4, 60);
        failures.record(StageFailure {
            stage: FailureStage::GraphExtraction,
            data_id: Uuid::new_v4(),
            chunk_id: Some(Uuid::new_v4()),
            error: "boom".to_string(),
            fails_item: true,
        });

        let input = SummarizedData {
            chunks: vec![test_chunk(Uuid::new_v4(), doc_id, "Hello world")],
            documents: vec![test_document_with_metadata(doc_id, None)],
            entities: vec![],
            timestamps: vec![],
            edges: vec![],
            claimed_existing_edges: vec![],
            handoff: PersistHandoff::default(),
            producers: ArtifactProducers::default(),
            dynamic_graphs: vec![],
            summaries: vec![],
            dataset_id,
            user_id: Some(Uuid::new_v4()),
            tenant_id: None,
            failures,
        };

        for (config, should_fail) in [
            (
                CognifyConfig::default().with_rollback_scope(RollbackScope::WholeRun),
                true,
            ),
            (
                CognifyConfig::default().with_rollback_scope(RollbackScope::FailedItems),
                true,
            ),
        ] {
            let task = make_add_data_points_task(
                Arc::new(cognee_graph::MockGraphDB::new()),
                Arc::new(MockVectorDB::new()),
                Arc::new(MockEmbeddingEngine::new(8)),
                db.clone(),
                config.clone(),
            );
            let TypedTask::Async(run) = task else {
                panic!("add_data_points task should be async");
            };
            let outcome = run(&input, ctx.clone()).await;
            assert_eq!(
                outcome.is_err(),
                should_fail,
                "scope {:?} must {} the run",
                config.rollback_scope,
                if should_fail { "fail" } else { "complete" }
            );
            if let Err(e) = outcome {
                assert!(
                    e.downcast_ref::<CognifyError>()
                        .is_some_and(|e| matches!(e, CognifyError::RunFailed { .. })),
                    "the task must return the typed error so cognify() can recover it"
                );
            }
        }
    }

    /// A one-model runtime schema every [`custom_person_answer`] satisfies.
    fn custom_person_schema() -> serde_json::Value {
        json!({
            "title": "Person",
            "type": "object",
            "properties": {
                "name": {"type": "string"},
                "metadata": {"type": "object", "default": {"identity_fields": ["name"]}}
            },
            "required": ["name"]
        })
    }

    fn custom_person_answer() -> String {
        json!({"name": "Alice"}).to_string()
    }

    /// The custom-schema extraction stage as the fused task runs it:
    /// extraction, then chunk attachment.
    async fn run_custom_extraction(
        input: &ExtractedChunks,
        config: &CognifyConfig,
    ) -> Result<ExtractedGraphData, CognifyError> {
        use cognee_test_utils::MockLlm;

        let llm = Arc::new(
            MockLlm::new(vec![custom_person_answer(); 8])
                .with_failing_markers(vec!["FAILMARKER".to_string()]),
        );
        let extracted = extract_dynamic_graphs_from_data(input, llm, config).await?;
        Ok(attach_dynamic_graphs(
            input,
            extracted,
            config.chunk_attachment,
        ))
    }

    /// The custom-schema extraction path collects its chunk failures like its
    /// sibling, and — like its sibling — leaves the output whole under
    /// `RunToEnd`, where the item-scoped sweep is what removes the failed
    /// file's contributions.
    #[tokio::test]
    async fn custom_extraction_collects_failures_under_run_to_end() {
        let (input, a, b, c) = three_chunk_files(Uuid::new_v4());
        let config = one_call_at_a_time(
            CognifyConfig::default()
                .with_graph_schema(custom_person_schema())
                .with_failure_stop(FailureStop::RunToEnd),
        );

        let result = run_custom_extraction(&input, &config)
            .await
            .expect("RunToEnd collects rather than propagates");

        assert_eq!(
            result
                .failures
                .failed_items()
                .iter()
                .copied()
                .collect::<Vec<_>>(),
            [b]
        );
        assert!(
            result.failures.unreached_items().is_empty(),
            "RunToEnd reaches every chunk"
        );
        assert_eq!(
            result
                .documents
                .iter()
                .map(|d| d.base.id)
                .collect::<Vec<_>>(),
            [a, b, c],
            "no partition under RunToEnd"
        );
        for chunk in &result.chunks {
            assert_eq!(
                chunk.contains.is_empty(),
                chunk.document_id == b,
                "only the failed chunk links to no extracted node"
            );
        }
    }

    /// Under a `FailFast` abort the failed and unreached files are dropped from
    /// the output, so a partially-extracted file cannot reach a later
    /// persisting stage.
    #[tokio::test]
    async fn custom_extraction_abort_drops_failed_and_unreached_files() {
        let (input, a, b, c) = three_chunk_files(Uuid::new_v4());
        let config = one_call_at_a_time(
            CognifyConfig::default()
                .with_graph_schema(custom_person_schema())
                .with_rollback_scope(RollbackScope::FailedItems),
        );

        let result = run_custom_extraction(&input, &config)
            .await
            .expect("FailedItems keeps the complete files");

        assert_eq!(
            result
                .documents
                .iter()
                .map(|d| d.base.id)
                .collect::<Vec<_>>(),
            [a],
            "only A is complete"
        );
        assert!(result.chunks.iter().all(|chunk| chunk.document_id == a));
        assert!(
            result.dynamic_graphs.iter().all(|graph| graph.data_id == a),
            "no graph of a failed or unreached file survives the abort"
        );
        assert_eq!(
            result
                .failures
                .failed_items()
                .iter()
                .copied()
                .collect::<Vec<_>>(),
            [b]
        );
        assert_eq!(
            result
                .failures
                .unreached_items()
                .iter()
                .copied()
                .collect::<Vec<_>>(),
            [c]
        );
    }

    /// WebPage and WebSite nodes are claimed before they are written, and the
    /// shared WebSite node gets one row per producing document — two URL
    /// documents on one domain share a physical node, so a single row would let
    /// deleting the first take a node the second still references.
    #[tokio::test]
    async fn web_page_nodes_are_recorded_before_they_are_written() {
        use cognee_database::ops::graph_storage::get_nodes_by_dataset;

        let dataset_id = Uuid::new_v4();
        let db = ledger_db(dataset_id).await;
        let doc_a = Uuid::new_v4();
        let doc_b = Uuid::new_v4();
        let documents = vec![
            test_document_with_metadata(doc_a, Some(url_metadata("https://example.com/a"))),
            test_document_with_metadata(doc_b, Some(url_metadata("https://example.com/b"))),
        ];
        let chunks = vec![
            test_chunk(Uuid::new_v4(), doc_a, "first"),
            test_chunk(Uuid::new_v4(), doc_b, "second"),
        ];
        let id = LedgerIdentity::new(None, Some(Uuid::new_v4()), dataset_id, None);

        // (a) A failing graph write still leaves the claims behind.
        let failing = Arc::new(cognee_graph::MockGraphDB::new());
        failing.set_add_nodes_error("graph is down");
        assert!(
            create_web_page_nodes(&documents, &chunks, failing.clone(), &db, id)
                .await
                .is_err()
        );
        assert_eq!(failing.node_count(), 0);
        assert!(
            !get_nodes_by_dataset(&db, dataset_id)
                .await
                .expect("query")
                .is_empty(),
            "the WebPage / WebSite nodes are claimed before the graph write"
        );

        // (b) The shared WebSite node is claimed once per producing document.
        create_web_page_nodes(
            &documents,
            &chunks,
            Arc::new(cognee_graph::MockGraphDB::new()),
            &db,
            id,
        )
        .await
        .expect("web page nodes must be written");

        let nodes = get_nodes_by_dataset(&db, dataset_id).await.expect("query");
        let site_slug = web_site_id("example.com");
        let site_rows: Vec<_> = nodes.iter().filter(|row| row.slug == site_slug).collect();
        assert_eq!(
            site_rows.len(),
            2,
            "one WebSite row per producing document, so the last owner takes it"
        );
        let mut owners: Vec<Uuid> = site_rows.iter().map(|row| row.data_id).collect();
        owners.sort();
        let mut expected = vec![doc_a, doc_b];
        expected.sort();
        assert_eq!(owners, expected);
    }

    /// The DLT teardown's schema nodes and FK edges are claimed before they are
    /// written, with the attribution the ledger already uses elsewhere: nil for
    /// an artifact that spans data items, the producing document for a
    /// row-level edge.
    #[tokio::test]
    async fn dlt_fk_edges_are_recorded_before_they_are_written() {
        use cognee_database::ops::graph_storage::{get_edges_by_dataset, get_nodes_by_dataset};

        let dataset_id = Uuid::new_v4();
        let db = ledger_db(dataset_id).await;
        let doc_id = Uuid::new_v4();
        let run_id = Uuid::new_v4();

        let mut base = DataPoint::new("DltRowDocument", None);
        base.id = doc_id;
        let document = Document {
            base,
            document_type: "dlt_row".to_string(),
            name: "orders.json".to_string(),
            raw_data_location: "file:///tmp/orders.json".to_string(),
            mime_type: "application/json".to_string(),
            extension: "json".to_string(),
            data_id: doc_id,
            external_metadata: Some(
                json!({
                    "source": "dlt",
                    "table_name": "orders",
                    "dlt_db_name": "shop",
                    "schema_info": [{"name": "id"}],
                    "foreign_keys": [
                        {"column": "customer_id", "ref_table": "customers", "ref_column": "id"}
                    ],
                })
                .to_string(),
            ),
        };
        let id = LedgerIdentity::new(None, Some(Uuid::new_v4()), dataset_id, Some(run_id));

        // (a) A failing graph write still leaves the claims behind.
        let failing = Arc::new(cognee_graph::MockGraphDB::new());
        failing.set_add_nodes_error("graph is down");
        assert!(
            extract_dlt_fk_edges(
                std::slice::from_ref(&document),
                &dlt_chunks(std::slice::from_ref(&document)),
                failing.clone(),
                Arc::new(cognee_vector::MockVectorDB::new()),
                Arc::new(cognee_embedding::MockEmbeddingEngine::new(8)),
                &db,
                id,
                &CognifyConfig::default()
            )
            .await
            .is_err()
        );
        assert_eq!(failing.node_count(), 0);

        let nodes = get_nodes_by_dataset(&db, dataset_id).await.expect("query");
        let table_slug = Uuid::new_v5(&Uuid::NAMESPACE_OID, b"dlt:orders");
        let table_row = nodes
            .iter()
            .find(|row| row.slug == table_slug)
            .expect("the SchemaTable node must be claimed");
        assert_eq!(table_row.node_type, "SchemaTable");
        assert_eq!(
            table_row.data_id,
            Uuid::nil(),
            "one table node is shared by every row-document of that table"
        );
        assert_eq!(table_row.pipeline_run_id, Some(run_id));

        let edges = get_edges_by_dataset(&db, dataset_id).await.expect("query");
        let is_row_of = edges
            .iter()
            .find(|row| row.relationship_name == "is_row_of")
            .expect("the is_row_of edge must be claimed");
        assert_eq!(
            is_row_of.data_id, doc_id,
            "a row-level edge belongs to the document that produced it"
        );
        assert!(
            edges
                .iter()
                .any(|row| row.relationship_name == "has_foreign_key"
                    && row.data_id == Uuid::nil()),
            "the schema-level FK edge spans data items"
        );
    }

    /// The `DltRow` chunk each non-blank document would produce.
    fn dlt_chunks(documents: &[Document]) -> Vec<DocumentChunk> {
        documents
            .iter()
            .map(|d| {
                DocumentChunk::dlt_row(
                    dlt_row_chunk_id(d.base.id),
                    dlt_row_name(d),
                    "row".to_string(),
                    1,
                    0,
                    d.base.id,
                )
            })
            .collect()
    }

    /// One DLT row document as the ingestion produces it: the row's table, key,
    /// foreign keys, references and cell values in `external_metadata`.
    fn dlt_row_document(doc_id: Uuid, metadata: serde_json::Value) -> Document {
        let mut base = DataPoint::new("DltRowDocument", None);
        base.id = doc_id;
        Document {
            base,
            document_type: "dlt_row".to_string(),
            name: "row.json".to_string(),
            raw_data_location: "file:///tmp/row.json".to_string(),
            mime_type: "application/json".to_string(),
            extension: "json".to_string(),
            data_id: doc_id,
            external_metadata: Some(metadata.to_string()),
        }
    }

    /// The teardown hangs a row's edges on its `DltRow` chunk node (Python's
    /// DltRow), shares one `DltColumn` node between rows with the same cell
    /// value, and embeds the schema nodes into the collections the hybrid
    /// entity lane reads.
    #[tokio::test]
    async fn dlt_teardown_emits_row_edges_column_nodes_and_indexes_schema_nodes() {
        use cognee_graph::GraphDBTrait;

        let dataset_id = Uuid::new_v4();
        let db = ledger_db(dataset_id).await;
        let customer = dlt_row_document(
            Uuid::new_v4(),
            json!({
                "source": "dlt",
                "table_name": "customers",
                "primary_key_value": "7",
                "dlt_db_name": "shop",
                "schema_info": [{"name": "id"}],
                "foreign_keys": [],
                "column_values": {"status": "open"},
            }),
        );
        let order = dlt_row_document(
            Uuid::new_v4(),
            json!({
                "source": "dlt",
                "table_name": "orders",
                "primary_key_value": "1",
                "dlt_db_name": "shop",
                "schema_info": [{"name": "id"}],
                "foreign_keys": [
                    {"column": "customer_id", "ref_table": "customers", "ref_column": "id"}
                ],
                "fk_references": [{
                    "column": "customer_id",
                    "target_table": "customers",
                    "target_data_id": customer.base.id.to_string(),
                    "relationship_name": "customer_id_references_customers",
                }],
                "column_values": {"status": "open", "total": 12, "note": ""},
            }),
        );

        let graph = Arc::new(cognee_graph::MockGraphDB::new());
        let vector = Arc::new(cognee_vector::MockVectorDB::new());
        let id = LedgerIdentity::new(None, Some(Uuid::new_v4()), dataset_id, Some(Uuid::new_v4()));
        extract_dlt_fk_edges(
            &[order.clone(), customer.clone()],
            &dlt_chunks(&[order.clone(), customer.clone()]),
            graph.clone(),
            vector.clone(),
            Arc::new(cognee_embedding::MockEmbeddingEngine::new(8)),
            &db,
            id,
            &CognifyConfig::default(),
        )
        .await
        .expect("teardown");

        let order_row = dlt_row_chunk_id(order.base.id).to_string();
        let customer_row = dlt_row_chunk_id(customer.base.id).to_string();
        let table = |name: &str| {
            Uuid::new_v5(&Uuid::NAMESPACE_OID, format!("dlt:{name}").as_bytes()).to_string()
        };
        let (_, edges) = graph.get_graph_data().await.expect("graph data");
        let has = |source: &str, target: &str, name: &str| {
            edges
                .iter()
                .any(|(s, t, n, _)| s == source && t == target && n == name)
        };
        assert!(has(&order_row, &table("orders"), "is_row_of"));
        assert!(has(&customer_row, &table("customers"), "is_row_of"));
        // Python's `SchemaTable.description`, with the table's row count.
        let (nodes, _) = graph.get_graph_data().await.expect("graph data");
        let description = |name: &str| {
            let id = table(name);
            nodes
                .iter()
                .find(|(node_id, _)| *node_id == id)
                .and_then(|(_, data)| data.get("description").and_then(|d| d.as_str()))
                .map(str::to_string)
        };
        assert_eq!(
            description("orders").as_deref(),
            Some("Relational table 'orders' from shop with 1 rows, loaded through dlt.")
        );
        assert!(
            has(
                &order_row,
                &customer_row,
                "customer_id_references_customers"
            ),
            "a foreign key links the two rows' chunk nodes"
        );

        // One DltColumn per unique (table, column, value); empty cells name none.
        let status = |t: &str| {
            Uuid::new_v5(
                &Uuid::NAMESPACE_OID,
                format!("dlt:colval:{t}:status:open").as_bytes(),
            )
            .to_string()
        };
        assert!(has(&order_row, &status("orders"), "status"));
        assert!(has(&customer_row, &status("customers"), "status"));
        let column_edges = edges.iter().filter(|(_, _, n, _)| n == "total").count();
        assert_eq!(column_edges, 1, "numbers become values too");
        assert!(
            edges.iter().all(|(_, _, n, _)| n != "note"),
            "an empty cell has no value node"
        );

        for (data_type, field, size) in [
            ("SchemaTable", "name", 2),
            ("SchemaTable", "description", 2),
            ("SchemaRelationship", "name", 1),
            ("SchemaRelationship", "description", 1),
            ("DltColumn", "properties", 3),
        ] {
            assert_eq!(
                vector.collection_size(data_type, field).await.unwrap(),
                size,
                "{data_type}_{field}"
            );
        }
    }

    /// A row whose text is blank produces no `DltRow` chunk, so no edge may
    /// leave it or point at it (a Postgres graph rejects dangling endpoints),
    /// and a DltColumn node is claimed once per referencing row document.
    #[tokio::test]
    async fn dlt_teardown_skips_rows_without_a_chunk() {
        use cognee_database::ops::graph_storage::get_nodes_by_dataset;
        use cognee_graph::GraphDBTrait;

        let dataset_id = Uuid::new_v4();
        let db = ledger_db(dataset_id).await;
        let empty = dlt_row_document(
            Uuid::new_v4(),
            json!({
                "source": "dlt",
                "table_name": "customers",
                "primary_key_value": "7",
                "dlt_db_name": "shop",
                "schema_info": [],
                "foreign_keys": [],
                "column_values": {"status": "open"},
            }),
        );
        let order = dlt_row_document(
            Uuid::new_v4(),
            json!({
                "source": "dlt",
                "table_name": "orders",
                "primary_key_value": "1",
                "dlt_db_name": "shop",
                "schema_info": [],
                "foreign_keys": [],
                "fk_references": [{
                    "column": "customer_id",
                    "target_table": "customers",
                    "target_data_id": empty.base.id.to_string(),
                    "relationship_name": "customer_id_references_customers",
                }],
                "column_values": {"status": "open", "paid": true},
            }),
        );
        let order2 = dlt_row_document(
            Uuid::new_v4(),
            json!({
                "source": "dlt",
                "table_name": "orders",
                "primary_key_value": "2",
                "dlt_db_name": "shop",
                "schema_info": [],
                "foreign_keys": [],
                "column_values": {"status": "open"},
            }),
        );

        let graph = Arc::new(cognee_graph::MockGraphDB::new());
        let id = LedgerIdentity::new(None, Some(Uuid::new_v4()), dataset_id, Some(Uuid::new_v4()));
        let docs = [empty.clone(), order.clone(), order2.clone()];
        // The blank row produced no chunk.
        let chunks = dlt_chunks(&[order.clone(), order2.clone()]);
        extract_dlt_fk_edges(
            &docs,
            &chunks,
            graph.clone(),
            Arc::new(cognee_vector::MockVectorDB::new()),
            Arc::new(cognee_embedding::MockEmbeddingEngine::new(8)),
            &db,
            id,
            &CognifyConfig::default(),
        )
        .await
        .expect("teardown");

        let empty_row = dlt_row_chunk_id(empty.base.id).to_string();
        let (nodes, edges) = graph.get_graph_data().await.expect("graph data");
        assert!(!edges.is_empty());
        assert!(
            edges
                .iter()
                .all(|(s, t, _, _)| *s != empty_row && *t != empty_row),
            "no edge references a chunk that was never written"
        );
        let node_ids: HashSet<String> = nodes.iter().map(|(id, _)| id.clone()).collect();
        for (s, t, n, _) in &edges {
            let row_edge = *s == dlt_row_chunk_id(order.base.id).to_string()
                || *s == dlt_row_chunk_id(order2.base.id).to_string();
            assert!(
                !row_edge || node_ids.contains(t),
                "{n} targets a missing node"
            );
        }

        // `status: open` is shared by two producing rows; `paid` by one.
        // Bool cells render as Python's `str()`.
        let owners = |value: &str| {
            let slug = Uuid::new_v5(&Uuid::NAMESPACE_OID, value.as_bytes());
            let db = &db;
            async move {
                get_nodes_by_dataset(db, dataset_id)
                    .await
                    .expect("query")
                    .into_iter()
                    .filter(|n| n.slug == slug)
                    .map(|n| n.data_id)
                    .collect::<HashSet<_>>()
            }
        };
        assert_eq!(
            owners("dlt:colval:orders:status:open").await,
            HashSet::from([order.base.id, order2.base.id])
        );
        assert_eq!(
            owners("dlt:colval:orders:paid:True").await,
            HashSet::from([order.base.id])
        );
        assert!(owners("dlt:colval:customers:status:open").await.is_empty());
    }

    /// Every arm of `dlt_row_name`.
    #[test]
    fn dlt_row_name_covers_every_fallback() {
        let named = |meta: serde_json::Value| dlt_row_name(&dlt_row_document(Uuid::new_v4(), meta));
        assert_eq!(
            named(json!({"table_name": "t", "primary_key_value": "a"})),
            "t:a"
        );
        assert_eq!(
            named(json!({"table_name": "t", "primary_key_value": 42})),
            "t:42"
        );
        assert_eq!(named(json!({"table_name": "t"})), "t");
        assert_eq!(
            named(json!({"table_name": "t", "primary_key_value": ""})),
            "t"
        );
        assert_eq!(
            named(json!({"table_name": "t", "primary_key_value": null})),
            "t"
        );
        assert_eq!(named(json!({"primary_key_value": "a"})), "row.json");
        let mut no_meta = dlt_row_document(Uuid::new_v4(), json!({}));
        no_meta.external_metadata = None;
        assert_eq!(dlt_row_name(&no_meta), "row.json");
    }

    /// The model keeps the literals `cognee-models` cannot derive from the
    /// chunker.
    #[test]
    fn dlt_row_literals_match_the_chunker() {
        let chunk =
            DocumentChunk::dlt_row(Uuid::new_v4(), "t".into(), "x".into(), 1, 0, Uuid::new_v4());
        assert_eq!(chunk.cut_type, cognee_chunking::CutType::DltRow.to_string());
        assert_eq!(DLT_ROW_TYPE, "DltRow");
    }

    #[test]
    fn dlt_cell_text_renders_booleans_like_python() {
        assert_eq!(dlt_cell_text(&json!(true)).as_deref(), Some("True"));
        assert_eq!(dlt_cell_text(&json!(false)).as_deref(), Some("False"));
        assert_eq!(dlt_cell_text(&json!(12)).as_deref(), Some("12"));
        assert_eq!(dlt_cell_text(&json!("")), None);
    }

    // ----- The existing-edge check on resolved ids (SDK-1694 O2) -----

    /// An ontology that canonicalises the individual "Rostov" to
    /// `nikolai_rostov`, and knows nothing else.
    struct CanonicalRostov;

    impl cognee_ontology::OntologyResolver for CanonicalRostov {
        fn find_closest_match(
            &self,
            _: &str,
            _: &str,
        ) -> cognee_ontology::OntologyResult<Option<String>> {
            Ok(None)
        }

        fn get_subgraph(
            &self,
            node_name: &str,
            node_type: &str,
            _directed: bool,
        ) -> cognee_ontology::OntologyResult<cognee_ontology::traits::OntologySubgraph> {
            if (node_name, node_type) != ("Rostov", "individuals") {
                return Ok((vec![], vec![], None));
            }
            let root = cognee_ontology::AttachedOntologyNode {
                uri: "http://test.org#nikolai_rostov".to_string(),
                name: "nikolai_rostov".to_string(),
                category: cognee_ontology::NodeCategory::Individuals,
            };
            Ok((vec![], vec![], Some(root)))
        }

        fn is_loaded(&self) -> bool {
            true
        }
    }

    /// Run the extraction stage twice against one graph database: first a
    /// document whose chunk the LLM answers with `first`, then another whose
    /// chunk it answers with `second`. Returns the second run's result, the
    /// ledger rows labelled `label` and the two document ids.
    async fn extract_twice(
        first: serde_json::Value,
        second: serde_json::Value,
        resolver: Arc<dyn OntologyResolver>,
        label: &str,
    ) -> (
        ExtractedGraphData,
        Vec<cognee_database::GraphEdge>,
        [Uuid; 2],
    ) {
        use cognee_database::ops::graph_storage::get_edges_by_dataset;
        use cognee_test_utils::MockLlm;

        let dataset_id = Uuid::new_v4();
        let db = ledger_db(dataset_id).await;
        let graph_db: Arc<dyn GraphDBTrait> = Arc::new(cognee_graph::MockGraphDB::new());
        let documents = [Uuid::new_v4(), Uuid::new_v4()];
        let mut second_result = None;
        for (document, answer) in documents.iter().zip([first, second]) {
            let input = ExtractedChunks {
                chunks: vec![test_chunk(Uuid::new_v4(), *document, "Some text.")],
                documents: vec![test_document_with_metadata(*document, None)],
                dataset_id,
                user_id: Some(Uuid::new_v4()),
                tenant_id: None,
                failures: FailureReport::default(),
            };
            second_result = Some(
                extract_graph_from_data(
                    &input,
                    Arc::new(MockLlm::new(vec![answer.to_string()])),
                    Arc::clone(&graph_db),
                    Arc::clone(&resolver),
                    &db,
                    Some(Uuid::new_v4()),
                    &CognifyConfig::default(),
                    None,
                    None,
                )
                .await
                .unwrap(),
            );
        }
        let rows = get_edges_by_dataset(&db, dataset_id)
            .await
            .unwrap()
            .into_iter()
            .filter(|row| row.relationship_name == label)
            .collect();
        (second_result.unwrap(), rows, documents)
    }

    /// The second run wrote no edge, and both documents own
    /// the one edge the first run wrote: the second through its claim.
    fn assert_claimed_not_written(
        second: &ExtractedGraphData,
        rows: &[cognee_database::GraphEdge],
        documents: [Uuid; 2],
        label: &str,
        expected: (Uuid, Uuid),
    ) {
        assert!(
            second.edges.is_empty(),
            "the second run writes the existing {label} edge again: {:?}",
            second.edges
        );
        let owners: BTreeSet<Uuid> = rows.iter().map(|row| row.data_id).collect();
        assert_eq!(owners, BTreeSet::from(documents), "one claim per document");
        assert!(
            rows.iter()
                .all(|row| { (row.source_node_id, row.destination_node_id) == expected })
        );
    }

    fn rostov_lives_in_moscow(id: &str, name: &str, label: &str) -> serde_json::Value {
        json!({
            "nodes": [
                {"id": id, "name": name, "type": "Person", "description": ""},
                {"id": "moscow", "name": "Moscow", "type": "City", "description": ""}
            ],
            "edges": [{"source_node_id": id, "target_node_id": "moscow", "relationship_name": label}]
        })
    }

    /// Ticket test 12: node id `Rostov`, name "Nicholas Rostov". The entity's
    /// id comes from the name, so a check keyed on the node id missed the
    /// edge and the second run wrote it again.
    #[tokio::test]
    async fn the_existing_edge_check_uses_the_name_based_entity_id() {
        let graph = rostov_lives_in_moscow("Rostov", "Nicholas Rostov", "lives_in");
        let (second, rows, documents) = extract_twice(
            graph.clone(),
            graph,
            Arc::new(cognee_ontology::NoOpOntologyResolver::new()),
            "lives_in",
        )
        .await;
        assert_claimed_not_written(
            &second,
            &rows,
            documents,
            "lives_in",
            (Entity::id_for("Nicholas Rostov"), Entity::id_for("Moscow")),
        );
    }

    /// Ticket test 12, an ontology-canonicalised entity: the edge is stored on
    /// the canonical id, which no node id names.
    #[tokio::test]
    async fn the_existing_edge_check_uses_the_ontology_canonical_id() {
        let graph = rostov_lives_in_moscow("rostov", "Rostov", "lives_in");
        let (second, rows, documents) =
            extract_twice(graph.clone(), graph, Arc::new(CanonicalRostov), "lives_in").await;
        assert_claimed_not_written(
            &second,
            &rows,
            documents,
            "lives_in",
            (Entity::id_for("nikolai_rostov"), Entity::id_for("Moscow")),
        );
    }

    /// Ticket test 12, a timestamp edge, drawn from the timestamp so it is
    /// also reversed: the edge is stored on the Timestamp's id.
    #[tokio::test]
    async fn the_existing_edge_check_finds_a_timestamp_edge() {
        let graph = json!({
            "nodes": [
                {"id": "marie", "name": "Marie Curie", "type": "Person", "description": ""},
                {"id": "birth", "name": "1867", "type": "Timestamp", "description": ""}
            ],
            "edges": [{"source_node_id": "birth", "target_node_id": "marie", "relationship_name": "birth_year_of"}]
        });
        let (second, rows, documents) = extract_twice(
            graph.clone(),
            graph,
            Arc::new(cognee_ontology::NoOpOntologyResolver::new()),
            "birth_year_of",
        )
        .await;
        assert_claimed_not_written(
            &second,
            &rows,
            documents,
            "birth_year_of",
            (
                Entity::id_for("Marie Curie"),
                cognee_models::Timestamp::id_for("1867"),
            ),
        );
    }

    /// Ticket test 6, the database half: a run that says `Born In` finds the
    /// `born_in` edge an earlier run wrote.
    #[tokio::test]
    async fn the_existing_edge_check_finds_an_edge_under_its_normalised_label() {
        let (second, rows, documents) = extract_twice(
            rostov_lives_in_moscow("rostov", "Rostov", "born_in"),
            rostov_lives_in_moscow("rostov", "Rostov", "Born In"),
            Arc::new(cognee_ontology::NoOpOntologyResolver::new()),
            "born_in",
        )
        .await;
        assert_claimed_not_written(
            &second,
            &rows,
            documents,
            "born_in",
            (Entity::id_for("Rostov"), Entity::id_for("Moscow")),
        );
    }

    /// An ontology whose class `Person` is an `Agent`: matching the type
    /// brings the edge `person -is_a-> agent` along.
    struct PersonIsAnAgent;

    impl cognee_ontology::OntologyResolver for PersonIsAnAgent {
        fn find_closest_match(
            &self,
            _: &str,
            _: &str,
        ) -> cognee_ontology::OntologyResult<Option<String>> {
            Ok(None)
        }

        fn get_subgraph(
            &self,
            node_name: &str,
            node_type: &str,
            _directed: bool,
        ) -> cognee_ontology::OntologyResult<cognee_ontology::traits::OntologySubgraph> {
            if (node_name, node_type) != ("Person", "classes") {
                return Ok((vec![], vec![], None));
            }
            let class = |name: &str| cognee_ontology::AttachedOntologyNode {
                uri: format!("http://test.org#{name}"),
                name: name.to_string(),
                category: cognee_ontology::NodeCategory::Classes,
            };
            Ok((
                vec![class("agent")],
                vec![(
                    "person".to_string(),
                    "is_a".to_string(),
                    "agent".to_string(),
                )],
                Some(class("person")),
            ))
        }

        fn is_loaded(&self) -> bool {
            true
        }
    }

    /// An ontology edge the graph already holds is not written again (on
    /// `main` before O2 its existence check never matched, so every run
    /// rewrote it). Since SDK-1694 O5a each document whose ontology lookup
    /// brought it in owns it: the first run's row for its document, and the
    /// second run's claim for its own — as Python's in-graph provenance
    /// attaches each document's ref. Since O6 there is no nil row beside them,
    /// so the edge goes with the last of the two.
    #[tokio::test]
    async fn an_existing_ontology_edge_is_not_written_again_but_claimed() {
        let graph = json!({
            "nodes": [{"id": "ada", "name": "Ada Lovelace", "type": "Person", "description": ""}],
            "edges": []
        });
        let (second, rows, documents) =
            extract_twice(graph.clone(), graph, Arc::new(PersonIsAnAgent), "is_a").await;

        assert!(second.edges.is_empty(), "rewritten: {:?}", second.edges);
        let owners: BTreeSet<Uuid> = rows.iter().map(|row| row.data_id).collect();
        assert_eq!(
            owners,
            BTreeSet::from([documents[0], documents[1]]),
            "{rows:?}"
        );
        assert!(rows.iter().all(|row| {
            (row.source_node_id, row.destination_node_id)
                == (EntityType::id_for("person"), EntityType::id_for("agent"))
        }));
    }

    /// Extracted labels `Is A` and `Contains` normalise to the structural
    /// names, as in Python. Between two entities they are still extracted
    /// edges: owned by their document, and a `contains` row keyed on its
    /// edge text, as Python's `upsert_edges` keys every `contains` edge.
    #[tokio::test]
    async fn extracted_is_a_and_contains_edges_are_ordinary_extracted_edges() {
        use cognee_database::ops::graph_storage::get_edges_by_dataset;
        use cognee_test_utils::MockLlm;

        let graph = json!({
            "nodes": [
                {"id": "apple", "name": "Apple", "type": "Company", "description": ""},
                {"id": "beats", "name": "Beats", "type": "Company", "description": ""}
            ],
            "edges": [
                {"source_node_id": "beats", "target_node_id": "apple", "relationship_name": "Is A",
                 "description": "Beats is an Apple subsidiary."},
                {"source_node_id": "apple", "target_node_id": "beats", "relationship_name": "Contains"}
            ]
        });
        let dataset_id = Uuid::new_v4();
        let document = Uuid::new_v4();
        let db = ledger_db(dataset_id).await;
        let input = ExtractedChunks {
            chunks: vec![test_chunk(Uuid::new_v4(), document, "Apple owns Beats.")],
            documents: vec![test_document_with_metadata(document, None)],
            dataset_id,
            user_id: Some(Uuid::new_v4()),
            tenant_id: None,
            failures: FailureReport::default(),
        };
        let result = extract_graph_from_data(
            &input,
            Arc::new(MockLlm::new(vec![graph.to_string()])),
            Arc::new(cognee_graph::MockGraphDB::new()),
            Arc::new(cognee_ontology::NoOpOntologyResolver::new()),
            &db,
            Some(Uuid::new_v4()),
            &CognifyConfig::default(),
            None,
            None,
        )
        .await
        .unwrap();

        let (apple, beats) = (Entity::id_for("Apple"), Entity::id_for("Beats"));
        let edge = |label: &str| {
            result
                .edges
                .iter()
                .find(|edge| edge.relationship_name == label)
                .unwrap_or_else(|| panic!("no {label} edge in {:?}", result.edges))
        };
        let is_a = edge("is_a");
        assert_eq!(
            (is_a.source_entity_id, is_a.target_entity_id),
            (beats, apple)
        );
        let contains = edge("contains");
        assert_eq!(
            (contains.source_entity_id, contains.target_entity_id),
            (apple, beats)
        );
        let contains_text = contains.properties.get("edge_text").unwrap();
        assert!(!contains_text.is_empty(), "stamped before the ledger write");

        let rows = get_edges_by_dataset(&db, dataset_id).await.unwrap();
        let row = |source: Uuid, target: Uuid| {
            rows.iter()
                .find(|row| (row.source_node_id, row.destination_node_id) == (source, target))
                .unwrap_or_else(|| panic!("no row {source} -> {target} in {rows:?}"))
        };
        let is_a_row = row(beats, apple);
        assert_eq!(is_a_row.relationship_name, "is_a");
        assert_eq!(is_a_row.data_id, document);
        let contains_row = row(apple, beats);
        assert_eq!(&contains_row.relationship_name, contains_text);
        assert_eq!(contains_row.label.as_deref(), Some("contains"));
        assert_eq!(contains_row.data_id, document);
    }
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code — panics are acceptable failures"
)]
mod extract_cognify_outputs_tests {
    use super::*;

    /// Carries a **non-empty** heap-backed field on purpose. Whether the
    /// result was moved or cloned is otherwise unobservable — both produce
    /// equal values — but a move preserves the `Vec`'s allocation while a
    /// clone must allocate a fresh one, so `as_ptr()` discriminates. An empty
    /// `Vec` would not: its pointer is dangling and shared between instances.
    fn sample_result() -> CognifyResult {
        let mut result = CognifyResult::empty();
        result.pipeline_run_id = Some(Uuid::from_u128(7));
        result.already_completed = true;
        result.edge_types = vec![EdgeType::new_deterministic("works_at", None)];
        result
    }

    /// The sole handle is moved out of the `Arc`, not deep-cloned (SDK-507).
    ///
    /// The pointer assertion is what gives this test teeth: delete the
    /// `Arc::get_mut` fast path and the value assertions below still pass,
    /// because the clone fallback produces an equal result. Only the retained
    /// allocation proves the move actually happened.
    #[test]
    fn takes_the_result_when_the_arc_is_unique() {
        let result = sample_result();
        let heap_before = result.edge_types.as_ptr();
        let outputs: Vec<Arc<dyn Value>> = vec![Arc::new(result)];

        let extracted = extract_cognify_outputs(outputs).expect("downcast succeeds");

        assert_eq!(extracted.pipeline_run_id, Some(Uuid::from_u128(7)));
        assert!(extracted.already_completed);
        assert_eq!(extracted.edge_types.len(), 1);
        assert!(
            std::ptr::eq(extracted.edge_types.as_ptr(), heap_before),
            "a unique Arc must be moved out, not deep-cloned: the payload's \
             allocation should survive extraction untouched"
        );
    }

    /// A still-shared `Arc` falls back to the clone, so the payload is intact,
    /// the other handle never observes the vacated value, and the extracted
    /// result genuinely is a copy rather than a steal.
    #[test]
    fn clones_the_result_when_the_arc_is_shared() {
        let result = sample_result();
        let heap_before = result.edge_types.as_ptr();
        let shared: Arc<dyn Value> = Arc::new(result);
        let retained = Arc::clone(&shared);

        let extracted = extract_cognify_outputs(vec![shared]).expect("downcast succeeds");
        assert_eq!(extracted.pipeline_run_id, Some(Uuid::from_u128(7)));
        assert!(
            !std::ptr::eq(extracted.edge_types.as_ptr(), heap_before),
            "a shared Arc must be cloned, so the extracted payload owns a \
             fresh allocation"
        );

        let still_there = (*retained)
            .as_any()
            .downcast_ref::<CognifyResult>()
            .expect("the retained handle still holds a CognifyResult");
        assert_eq!(
            still_there.pipeline_run_id,
            Some(Uuid::from_u128(7)),
            "the shared path must not empty the value the other handle sees"
        );
        assert_eq!(
            still_there.edge_types.len(),
            1,
            "the retained handle keeps its own payload intact"
        );
    }

    #[test]
    fn reports_a_type_mismatch_for_an_empty_output_list() {
        let err = extract_cognify_outputs(vec![]).expect_err("no outputs is an error");
        assert!(matches!(
            err,
            CognifyError::OutputTypeMismatch {
                actual: "empty",
                ..
            }
        ));
    }
}
