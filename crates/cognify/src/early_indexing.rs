//! Early chunk indexing (SDK-1694 F2): Python's `indexing_pipeline` (SDK-397).
//!
//! Python's `cognify()` runs two pipelines per dataset
//! (`cognee/modules/cognify/memory_pipelines.py`): first `indexing_pipeline`
//! (`classify_documents` → `extract_chunks_from_documents` →
//! `index_chunks_for_search`), which stores every standard document's chunks
//! and the document itself in the graph and embeds the chunk text, with no
//! LLM call; then `cognify_pipeline`, which extracts the graph and, through
//! `find_indexed_chunks`, saves those chunks again without embedding them a
//! second time. `EARLY_CHUNK_INDEXING=false` or
//! `cognify(early_chunk_indexing=False)` leaves the first run out.
//!
//! Rust does the same inside the cognify run, between chunking and the first
//! LLM call ([`crate::document_stage`] calls [`index_chunks`] before it
//! dispatches anything), so the documents are read and chunked once:
//!
//! - **A run of its own.** The write is its own `indexing_pipeline` run: its
//!   `STARTED` and `COMPLETED` / `ERRORED` rows go to the cognify run's
//!   repository, after the cognify run's `STARTED` row (Python starts the
//!   cognify run first and runs the indexing run between its start and its
//!   work), and its ownership rows name the indexing run. The ledger keeps the
//!   run that *created* a row (`upsert_nodes_on`), so the cognify run's own
//!   save of the same chunks leaves them the indexing run's.
//! - **What it writes.** Per document, in input order: its chunks and the
//!   document as graph nodes, the chunks' `is_part_of` edges (NodeSet
//!   membership is a property, `belongs_to_set`, not an edge), their
//!   ownership rows, and the chunk and document vectors.
//!   No `EdgeType` point: Python's `index_chunks_for_search` calls
//!   `add_data_points(..., index_edges=False)`, and the cognify run's write
//!   indexes the edges. DLT rows are left out (Python routes a DLT manifest to
//!   an empty indexing task list), and so are code items, which never reach
//!   chunking.
//! - **What it saves later.** The cognify run's writer starts from a
//!   persistence state that takes these chunk and document vectors as
//!   written ([`crate::persist::PersistState::with_indexed_points`]): their
//!   graph nodes and ownership rows are written again, their vectors are not
//!   (Python `find_indexed_chunks`). The run's `embedding_count`,
//!   `indexed_fields` and retained `embeddings` include what was embedded
//!   here, so a run reports the same totals either way.
//! - **A failed extraction keeps the chunks searchable.** The cognify run's
//!   rollback selects the rows that run created, so whatever it sweeps —
//!   `failed_items`, `whole_run`, a failed item of a completed run, startup
//!   recovery of the cognify run — the indexed chunks and documents stay,
//!   as Python's rollback "selects artifacts by run id". Deleting the data
//!   item removes them with everything else it owns. The item's cognify
//!   completion marker is cleared as before, so the next run extracts it
//!   again (and indexes its chunks again: Rust does not look the chunks up in
//!   the vector store, see below).
//! - **Completion.** With `incremental_loading`, each indexed document is
//!   marked complete under `pipeline_status["indexing_pipeline"]`, as
//!   Python's per-item stamp. The cognify completion marker alone decides
//!   what a run skips; the indexing stamp only decides what startup recovery
//!   of an abandoned indexing run keeps (`cognee_delete::startup_recovery`),
//!   as in Python.
//! - **Failures.** What a failed save rolls back follows the cognify run's
//!   rollback scope, as Python rolls the indexing run back with the cognify
//!   handler:
//!   - `failed_items` (the default with `incremental_loading`): the document
//!     is rolled back alone (a sweep of the indexing run scoped to it), and
//!     the documents indexed before it keep their chunks, as Python's
//!     rollback keeps the items it stamped;
//!   - `whole_run` (the default without it): the whole indexing run is swept
//!     and the indexing markers it wrote are cleared, as Python's rollback
//!     keeps nothing when nothing is stamped. Indexing stops there, since
//!     nothing it wrote afterwards would stay;
//!   - `Nothing` (code only): nothing is swept.
//!
//!   Under `FailFast` (Python's default `RAISE_INCREMENTAL_LOADING_ERRORS=true`)
//!   indexing stops at the first failed document, as Python's `run_tasks`
//!   cancels every other item once one raises, and the cognify run fails with
//!   that cause before any LLM call: the document is `Failed`, every other
//!   one `Unreached`, and no document after it is indexed. Under `RunToEnd`
//!   (`failed_items`) indexing goes on with the next document, and the
//!   cognify run goes on and saves the chunks that are not indexed itself.
//!   Either way the indexing run is recorded `ERRORED`.
//!
//! Differences from Python:
//!
//! - **Stored data.** Python's indexing run skips an item an earlier run
//!   already indexed or cognified, and `find_indexed_chunks` asks the vector
//!   store which chunks already have a vector. Rust indexes every document
//!   the cognify run processes (a cognified one is never processed again
//!   with `incremental_loading`). Chunk ids are `uuid5(document_id-index)`,
//!   so a re-chunked document reuses ids for new text, and Python needs
//!   `retire_chunks_cut_differently` to drop the earlier cut; Rust rewrites
//!   every id the new cut uses, but chunks beyond the new cut's last index,
//!   left by an earlier indexing run whose extraction failed before the
//!   chunk size changed, stay (without entities) until the document is
//!   deleted, where Python retires them.
//! - **Cost.** A document whose extraction failed has its chunks embedded
//!   again on the next run. Python reads and chunks each document twice
//!   (once per run); Rust chunks once and indexes inside the cognify run, one
//!   document at a time with one embedding call each, where Python runs up
//!   to `data_per_batch` items at once.

use std::sync::Arc;

use cognee_core::pipeline::{PipelineRunInfo, PipelineRunStatus as CoreStatus, PipelineWatcher};
use cognee_core::pipeline_run_registry::DbPipelineWatcher;
use cognee_database::PipelineRunRepository;
use cognee_delete::{RunSweeper, SweepScope};
use cognee_models::{Document, DocumentChunk};
use tracing::{info, warn};
use uuid::Uuid;

use crate::config::CognifyConfig;
use crate::document_stage::{StageStamp, StageStores};
use crate::error::CognifyError;
use crate::failure::{FailureStage, FailureStop, RollbackScope, StageFailure};
use crate::persist::{PersistContext, PersistGroup, PersistOutputs, PersistState};
use crate::tasks::{
    COGNIFY_PIPELINE_STAMP_NAME, EXTRACT_GRAPH_TASK_NAME, ExtractedChunks, LedgerIdentity,
};

/// The pipeline name of the early chunk indexing run (Python
/// `INDEXING_PIPELINE_NAME`, `cognee/shared/pipeline_names.py`): its
/// `pipeline_runs` rows and its `pipeline_status` completion entries.
pub const INDEXING_PIPELINE_NAME: &str = "indexing_pipeline";

/// The run's early chunk indexing, filled in by [`crate::cognify`]
/// ([`CognifyConfig::early_indexing`]).
pub(crate) struct EarlyIndexing {
    /// Where the indexing run's `pipeline_runs` rows go: the cognify run's
    /// repository.
    pub(crate) repo: Arc<dyn PipelineRunRepository>,
    /// The cognify run's `tenant_id`, for the run rows.
    pub(crate) tenant_id: Option<Uuid>,
}

impl EarlyIndexing {
    pub(crate) fn new(repo: Arc<dyn PipelineRunRepository>, tenant_id: Option<Uuid>) -> Self {
        Self { repo, tenant_id }
    }
}

/// What the early indexing wrote, for the cognify run's writer.
#[derive(Default)]
pub(crate) struct IndexedChunks {
    /// Chunks whose vector point is written.
    pub(crate) chunks: Vec<Uuid>,
    /// Documents whose vector point is written.
    pub(crate) documents: Vec<Uuid>,
    /// The indexing run's share of the run's embedding totals.
    pub(crate) outputs: Option<PersistOutputs>,
    /// The indexing run's ownership marker, held until the cognify run's
    /// document stage drops this value. Closed when the indexing run's
    /// terminal row was written; when that write failed, the row is still
    /// `STARTED` and holding the OS lock keeps startup recovery in another
    /// process from sweeping the chunks while the cognify run still relies
    /// on them (it does not embed them again).
    pub(crate) _ownership: Option<cognee_core::RunOwnership>,
}

/// One document's share of the input: the document and its non-DLT chunks,
/// borrowed from the input so the pass holds a copy of one document at a
/// time.
struct DocumentToIndex<'a> {
    document: &'a Document,
    chunks: Vec<&'a DocumentChunk>,
}

/// The documents to index, in input order: every document of `input` with
/// at least one non-DLT chunk. Chunks with no document in the input (a
/// hand-built input) are left to the cognify run.
fn documents_to_index(input: &ExtractedChunks) -> Vec<DocumentToIndex<'_>> {
    let mut documents: Vec<DocumentToIndex<'_>> = input
        .documents
        .iter()
        .map(|document| DocumentToIndex {
            document,
            chunks: Vec::new(),
        })
        .collect();
    let position: std::collections::HashMap<Uuid, usize> = input
        .documents
        .iter()
        .enumerate()
        .map(|(index, document)| (document.base.id, index))
        .collect();
    for chunk in &input.chunks {
        if chunk.is_dlt_row() {
            continue;
        }
        if let Some(index) = position.get(&chunk.document_id) {
            documents[*index].chunks.push(chunk);
        }
    }
    documents.retain(|document| !document.chunks.is_empty());
    documents
}

/// Index the chunks of `input` before extraction (see the module docs).
///
/// Returns what was indexed. Fails only under `FailFast`, at the first
/// document whose save fails, with [`CognifyError::RunFailed`] naming that
/// document as failed and every other document unreached, before any LLM
/// call.
pub(crate) async fn index_chunks(
    input: &ExtractedChunks,
    stores: &StageStores,
    config: &CognifyConfig,
    stamp: &StageStamp,
    indexing: &EarlyIndexing,
) -> Result<IndexedChunks, CognifyError> {
    let documents = documents_to_index(input);
    if documents.is_empty() {
        info!(
            dataset_id = %input.dataset_id,
            "Skipping {INDEXING_PIPELINE_NAME}: no document needs it"
        );
        return Ok(IndexedChunks::default());
    }

    let watcher = DbPipelineWatcher::new(Arc::clone(&indexing.repo));
    let mut ownership = config
        .run_ownership_dir
        .as_deref()
        .map(cognee_core::RunOwnership::acquire);
    let mut run = PipelineRunInfo {
        run_id: Uuid::new_v4(),
        pipeline_id: cognee_core::pipeline::deterministic_pipeline_id(
            Some(INDEXING_PIPELINE_NAME),
            input.user_id,
            Some(input.dataset_id),
        )
        .unwrap_or_else(Uuid::new_v4),
        pipeline_name: INDEXING_PIPELINE_NAME.to_string(),
        user_id: input.user_id,
        tenant_id: indexing.tenant_id,
        dataset_id: Some(input.dataset_id),
        status: CoreStatus::Started,
        started_at: chrono::Utc::now(),
        completed_at: None,
        recovery_lock: ownership
            .as_ref()
            .and_then(cognee_core::RunOwnership::token),
    };
    watcher.on_pipeline_run_started(&run).await;
    info!(
        dataset_id = %input.dataset_id,
        pipeline_run_id = %run.run_id,
        documents = documents.len(),
        "Indexing chunks before entity extraction ({INDEXING_PIPELINE_NAME}), so chunk \
         searches answer while it runs"
    );

    let ledger = LedgerIdentity::new(
        input.tenant_id,
        input.user_id,
        input.dataset_id,
        Some(run.run_id),
    );
    let context = PersistContext {
        graph_db: &stores.graph_db,
        vector_db: &stores.vector_db,
        embedding_engine: &stores.embedding_engine,
        db: stores.db.as_ref(),
        ledger,
        evidence: None,
        user_id: input.user_id,
        config,
        run_chunk_documents: None,
        index_edge_types: false,
    };
    let fail_fast = config.failure_policy().stop == FailureStop::FailFast;
    let scope = config.effective_rollback_scope();
    let sweeper = RunSweeper::new(
        Arc::clone(&stores.db),
        Arc::clone(&stores.graph_db),
        Arc::clone(&stores.vector_db),
    );
    // The same stamps the cognify run's writer puts on its copies, so the
    // vectors written here are the ones it would have written.
    let user_label = stamp.user_label.as_deref();
    let stamped = |base: &mut cognee_models::DataPoint| {
        crate::tasks::stamp_provenance(
            base,
            COGNIFY_PIPELINE_STAMP_NAME,
            EXTRACT_GRAPH_TASK_NAME,
            user_label,
            stamp.extract_rank,
        );
    };
    let mut state = PersistState::default();
    let mut indexed = IndexedChunks::default();
    let mut failed: Option<(Uuid, CognifyError)> = None;
    let mut also_failed: Vec<(Uuid, String)> = Vec::new();
    let mut swept_whole_run = false;
    for entry in &documents {
        let data_id = entry.document.base.id;
        // One document's copy at a time, stamped.
        let mut document = entry.document.clone();
        stamped(&mut document.base);
        let chunks: Vec<DocumentChunk> = entry
            .chunks
            .iter()
            .map(|chunk| {
                let mut chunk = (*chunk).clone();
                stamped(&mut chunk.base);
                chunk
            })
            .collect();
        let group = PersistGroup {
            chunks: &chunks,
            documents: std::slice::from_ref(&document),
            ..PersistGroup::empty()
        };
        match crate::persist::persist_group(group, &mut state, &context).await {
            Ok(()) => {
                indexed
                    .chunks
                    .extend(chunks.iter().map(|chunk| chunk.base.id));
                indexed.documents.push(data_id);
                if config.incremental_loading
                    && let Err(error) =
                        cognee_database::ProvenanceDb::mark_pipeline_status_complete(
                            stores.db.as_ref(),
                            data_id,
                            input.dataset_id,
                            INDEXING_PIPELINE_NAME,
                        )
                        .await
                {
                    warn!(
                        data_id = %data_id,
                        "cognify: failed to write the indexing completion marker: {error}"
                    );
                }
            }
            Err(error) => {
                warn!(
                    data_id = %data_id,
                    pipeline_run_id = %run.run_id,
                    "cognify: indexing the document's chunks failed; rolling it back: {error}"
                );
                match scope {
                    // Python's per-item rollback of the indexing run: the
                    // failed item loses what it wrote, the items it completed
                    // keep theirs.
                    RollbackScope::FailedItems => {
                        let outcome = sweeper
                            .sweep_logging_failure(&SweepScope::for_data(
                                run.run_id,
                                input.dataset_id,
                                vec![data_id],
                            ))
                            .await;
                        for warning in &outcome.warnings {
                            warn!(pipeline_run_id = %run.run_id, "cognify: {warning}");
                        }
                    }
                    // Python's rollback without incremental loading: nothing
                    // is stamped, so it keeps nothing and the whole indexing
                    // run goes. Whatever is indexed after this would go too,
                    // so indexing stops here under either stop policy.
                    RollbackScope::WholeRun => {
                        sweep_whole_indexing_run(
                            &sweeper,
                            stores,
                            config,
                            run.run_id,
                            input.dataset_id,
                            &indexed.documents,
                        )
                        .await;
                        indexed.chunks.clear();
                        indexed.documents.clear();
                        swept_whole_run = true;
                    }
                    // A caller who keeps every partial write keeps this one.
                    RollbackScope::Nothing => {}
                }
                if failed.is_none() {
                    failed = Some((data_id, error));
                } else {
                    also_failed.push((data_id, error.to_string()));
                }
                // Python's `run_tasks` cancels every other item as soon as
                // one raises (`RAISE_INCREMENTAL_LOADING_ERRORS`, the
                // default): no later document is indexed.
                if fail_fast || swept_whole_run {
                    break;
                }
            }
        }
    }

    match &failed {
        None => {
            run.status = CoreStatus::Completed;
            run.completed_at = Some(chrono::Utc::now());
            if let Err(error) = watcher
                .on_pipeline_run_completed(&run, indexed.documents.len())
                .await
            {
                // The chunks are written either way; only the record of the
                // run is missing.
                warn!(
                    pipeline_run_id = %run.run_id,
                    "cognify: failed to record the indexing run as completed: {error}"
                );
                run.status = CoreStatus::Errored;
                watcher.on_pipeline_run_errored(&run, &error.0).await;
            }
            info!(
                dataset_id = %input.dataset_id,
                pipeline_run_id = %run.run_id,
                documents = indexed.documents.len(),
                chunks = indexed.chunks.len(),
                "Chunks indexed: chunk searches answer now; entity extraction is next"
            );
        }
        Some((data_id, error)) => {
            run.status = CoreStatus::Errored;
            run.completed_at = Some(chrono::Utc::now());
            watcher
                .on_pipeline_run_errored(&run, &error.to_string())
                .await;
            if !fail_fast {
                if swept_whole_run {
                    info!(
                        dataset_id = %input.dataset_id,
                        data_id = %data_id,
                        "Entity extraction runs anyway and saves every document's chunks itself"
                    );
                } else {
                    info!(
                        dataset_id = %input.dataset_id,
                        data_id = %data_id,
                        "Entity extraction runs anyway and saves the failed document's chunks \
                         itself"
                    );
                }
            }
        }
    }
    if let Some(ownership) = ownership.as_mut()
        && !watcher.terminal_write_failed()
    {
        ownership.mark_closed();
    }

    if fail_fast && let Some((data_id, error)) = failed {
        let mut report = input.failures.clone();
        report.record_error(
            StageFailure {
                stage: FailureStage::Persistence,
                data_id,
                chunk_id: None,
                error: error.to_string(),
                fails_item: true,
            },
            &error,
        );
        for (other, message) in also_failed {
            report.record(StageFailure {
                stage: FailureStage::Persistence,
                data_id: other,
                chunk_id: None,
                error: message,
                fails_item: true,
            });
        }
        for entry in &documents {
            let other = entry.document.base.id;
            if !report.failed_items().contains(&other) {
                report.mark_unreached(other);
            }
        }
        return Err(CognifyError::RunFailed {
            report: Box::new(report),
        });
    }

    // Swept whole, nothing indexed here stays: the cognify run embeds every
    // chunk itself and reports those embeddings.
    if !swept_whole_run {
        indexed.outputs = Some(state.into_outputs());
    }
    indexed._ownership = ownership;
    Ok(indexed)
}

/// Roll the whole indexing run back (its `whole_run` scope) and clear the
/// indexing completion marker of the documents it had already indexed, as
/// Python's rollback resets the stamp of the pipeline it rolls back.
async fn sweep_whole_indexing_run(
    sweeper: &RunSweeper,
    stores: &StageStores,
    config: &CognifyConfig,
    run_id: Uuid,
    dataset_id: Uuid,
    indexed_documents: &[Uuid],
) {
    let outcome = sweeper
        .sweep_logging_failure(&SweepScope::whole_run(run_id, dataset_id))
        .await;
    for warning in &outcome.warnings {
        warn!(pipeline_run_id = %run_id, "cognify: {warning}");
    }
    if !config.incremental_loading {
        // Nothing was stamped.
        return;
    }
    for data_id in indexed_documents {
        if let Err(error) = cognee_database::ProvenanceDb::clear_pipeline_status_for_data(
            stores.db.as_ref(),
            *data_id,
            dataset_id,
            &[INDEXING_PIPELINE_NAME],
        )
        .await
        {
            warn!(
                data_id = %data_id,
                "cognify: failed to clear the indexing completion marker: {error}"
            );
        }
    }
}
