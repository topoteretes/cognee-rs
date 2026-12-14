#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code — panics are acceptable failures"
)]
//! Early chunk indexing (SDK-1694 F2), end to end.
//!
//! Python's `cognify()` runs an `indexing_pipeline` before the cognify
//! pipeline (`cognee/modules/cognify/memory_pipelines.py`, on by default,
//! `EARLY_CHUNK_INDEXING`): every document's chunks are stored and embedded
//! under a run of their own before any LLM call, the cognify run does not
//! embed them again, and because the cognify run's rollback selects what that
//! run created, a document whose extraction fails keeps its chunks
//! searchable. These tests state that as what a caller observes: chunk search
//! answers, graph nodes, ledger rows, completion markers and the run rows.
//!
//! Offline throughout — see `rollback_harness`.

use crate::rollback_harness;

use std::collections::BTreeSet;
use std::sync::Arc;

use cognee_cognify::early_indexing::INDEXING_PIPELINE_NAME;
use cognee_cognify::{
    CognifyConfig, FailureStage, FailureStop, ItemStatus, RollbackScope,
    tasks::COGNIFY_PIPELINE_STAMP_NAME,
};
use cognee_database::{DeleteDb, PipelineRun, PipelineRunStatus};
use cognee_delete::{DeleteMode, DeleteRequest, DeleteScope, DeleteService};
use cognee_embedding::MockEmbeddingEngine;
use cognee_search::{SearchBuilder, SearchRequest, SearchType, types::SearchOutput};
use cognee_test_utils::MockLlm;
use cognee_vector::VectorDB;
use rollback_harness::{CountingLlm, Harness, extraction_config, failed_report};
use serde_json::json;
use uuid::Uuid;

/// The rollback harness's config with early chunk indexing back on: its
/// default, which the harness pins off for the rollback tests.
fn early(config: CognifyConfig) -> CognifyConfig {
    config.with_early_chunk_indexing(true)
}

/// The texts a CHUNKS search over the harness's stores returns.
async fn chunk_search(harness: &Harness, query: &str) -> Vec<String> {
    let orchestrator = SearchBuilder::new(
        Arc::clone(&harness.vector_db) as Arc<dyn VectorDB>,
        Arc::new(MockEmbeddingEngine::new(8)),
        Arc::clone(&harness.graph_db) as _,
        Arc::new(MockLlm::empty()),
        harness.db.clone(),
    )
    .build();
    let mut request: SearchRequest =
        serde_json::from_value(json!({ "query_text": query, "top_k": 50 })).unwrap();
    request.search_type = SearchType::Chunks;
    let output = orchestrator.search(&request).await.expect("chunk search");
    match output.result {
        SearchOutput::Items(items) => items
            .iter()
            .filter_map(|item| item.payload["text"].as_str().map(str::to_string))
            .collect(),
        other => panic!("expected chunk items, got {other:?}"),
    }
}

/// The dataset's `pipeline_runs` rows, oldest first.
async fn runs(harness: &Harness) -> Vec<PipelineRun> {
    let mut runs = harness
        .repo
        .list_recent(Some(harness.dataset_id), 100)
        .await
        .expect("list pipeline runs");
    runs.reverse();
    runs
}

/// `(pipeline_name, status)` of every row, oldest first.
async fn run_trail(harness: &Harness) -> Vec<(String, PipelineRunStatus)> {
    runs(harness)
        .await
        .into_iter()
        .map(|run| (run.pipeline_name, run.status))
        .collect()
}

/// The run id of the newest row of `pipeline`.
async fn run_id_of(harness: &Harness, pipeline: &str) -> Uuid {
    runs(harness)
        .await
        .into_iter()
        .rev()
        .find(|run| run.pipeline_name == pipeline)
        .map(|run| run.pipeline_run_id)
        .unwrap_or_else(|| panic!("no {pipeline} row"))
}

/// The run ids the ledger rows of `data_id`'s nodes of `node_type` name.
async fn ledger_runs(harness: &Harness, data_id: Uuid, node_type: &str) -> BTreeSet<Uuid> {
    harness
        .ledger_nodes()
        .await
        .into_iter()
        .filter(|row| row.data_id == data_id && row.node_type == node_type)
        .filter_map(|row| row.pipeline_run_id)
        .collect()
}

/// The number of points in the `DocumentChunk_text` collection.
async fn chunk_points(harness: &Harness) -> usize {
    harness
        .vector_db
        .collection_size("DocumentChunk", "text")
        .await
        .unwrap_or(0)
}

/// Which of `data_ids` carry the `indexing_pipeline` completion stamp.
async fn indexing_stamped(harness: &Harness, data_ids: &[Uuid]) -> BTreeSet<Uuid> {
    cognee_database::ops::data::get_pipeline_completed_data_ids(
        &harness.db,
        harness.dataset_id,
        data_ids,
        INDEXING_PIPELINE_NAME,
    )
    .await
    .expect("read the indexing stamps")
}

fn started_then(pipeline: &str, status: PipelineRunStatus) -> [(String, PipelineRunStatus); 2] {
    [
        (pipeline.to_string(), PipelineRunStatus::Started),
        (pipeline.to_string(), status),
    ]
}

/// The default is on, as Python's `CognifyConfig.early_chunk_indexing`.
#[test]
fn early_chunk_indexing_is_on_by_default() {
    assert!(CognifyConfig::default().early_chunk_indexing);
    assert!(
        !CognifyConfig::default()
            .with_early_chunk_indexing(false)
            .early_chunk_indexing
    );
}

/// The ticket's case: extraction fails for one document. Its chunks were
/// indexed before the first LLM call, under the indexing run, so the
/// cognify run's rollback leaves them: CHUNKS still finds the text, while
/// the document is not marked complete and its outcome is `Failed`. The
/// documents the run completed keep everything, as before.
#[tokio::test]
async fn a_failed_extraction_keeps_its_chunks_searchable() {
    let mut harness = Harness::new().await;
    let first = harness.add_file("Alice works at Acme.").await;
    let bad = harness
        .add_file("Bob FAILMARKER keeps his notes here.")
        .await;
    let last = harness.add_file("Carol also works at Acme.").await;

    let report = failed_report(
        harness
            .run(&early(extraction_config()).with_failure_stop(FailureStop::RunToEnd))
            .await,
        "the failed document fails the run",
    );
    assert_eq!(report.failed_items(), &BTreeSet::from([bad]), "{report}");
    let outcomes: Vec<(Uuid, ItemStatus)> = report
        .item_outcomes()
        .iter()
        .map(|outcome| (outcome.data_id, outcome.status))
        .collect();
    assert_eq!(
        outcomes,
        vec![
            (first, ItemStatus::Completed),
            (bad, ItemStatus::Failed),
            (last, ItemStatus::Completed),
        ]
    );

    let texts = chunk_search(&harness, "Bob keeps notes").await;
    assert!(
        texts.iter().any(|text| text.contains("Bob FAILMARKER")),
        "the failed document's chunk is still found: {texts:?}"
    );
    assert!(texts.iter().any(|text| text.contains("Alice")), "{texts:?}");
    assert!(texts.iter().any(|text| text.contains("Carol")), "{texts:?}");
    assert!(
        harness.graph_node_id_set().await.contains(&bad.to_string()),
        "the failed document's Document node stays"
    );
    assert!(!harness.is_marked(bad).await, "it is not marked complete");
    assert!(harness.is_marked(first).await && harness.is_marked(last).await);

    // The chunks and documents belong to the indexing run; the cognify run
    // owns only what extraction added.
    let indexing = run_id_of(&harness, INDEXING_PIPELINE_NAME).await;
    let cognify = run_id_of(&harness, COGNIFY_PIPELINE_STAMP_NAME).await;
    for data_id in [first, bad, last] {
        assert_eq!(
            ledger_runs(&harness, data_id, "DocumentChunk").await,
            BTreeSet::from([indexing])
        );
    }
    assert_eq!(
        ledger_runs(&harness, first, "Entity").await,
        BTreeSet::from([cognify])
    );
    assert!(
        ledger_runs(&harness, bad, "Entity").await.is_empty(),
        "the failed document's extraction rows are swept"
    );

    // The cognify run starts first and the indexing run works inside it, as
    // Python's chain does; the indexing run completed.
    let trail = run_trail(&harness).await;
    assert_eq!(
        trail[0],
        (
            COGNIFY_PIPELINE_STAMP_NAME.to_string(),
            PipelineRunStatus::Started
        )
    );
    assert_eq!(
        trail[1..3],
        started_then(INDEXING_PIPELINE_NAME, PipelineRunStatus::Completed)
    );
    assert_eq!(
        trail.last().unwrap(),
        &(
            COGNIFY_PIPELINE_STAMP_NAME.to_string(),
            PipelineRunStatus::Errored
        )
    );

    // The next run extracts only the failed document; its chunk is indexed
    // again (same id, one point), and it completes.
    let llm = Arc::new(CountingLlm::lenient(8));
    harness
        .run_over(
            &early(extraction_config()),
            &[first, bad, last],
            llm.clone(),
        )
        .await
        .expect("the retry completes");
    assert_eq!(llm.call_count(), 1, "only the failed document is extracted");
    assert!(harness.is_marked(bad).await);
    assert_eq!(chunk_points(&harness).await, 3, "one point per chunk");
}

/// With `incremental_loading` off the scope is `whole_run`: the failed run
/// sweeps everything the cognify run created, and every document's chunks
/// stay searchable, as Python's whole-run rollback selects the cognify run's
/// artifacts only.
#[tokio::test]
async fn a_whole_run_rollback_keeps_the_indexed_chunks() {
    let mut harness = Harness::new().await;
    let first = harness.add_file("Alice works at Acme.").await;
    let bad = harness
        .add_file("Bob FAILMARKER keeps his notes here.")
        .await;

    let config = early(extraction_config()).with_incremental_loading(false);
    assert_eq!(config.effective_rollback_scope(), RollbackScope::WholeRun);
    failed_report(harness.run(&config).await, "the run fails");

    let texts = chunk_search(&harness, "notes").await;
    assert!(texts.iter().any(|t| t.contains("Alice")), "{texts:?}");
    assert!(texts.iter().any(|t| t.contains("Bob")), "{texts:?}");
    for data_id in [first, bad] {
        assert!(
            ledger_runs(&harness, data_id, "Entity").await.is_empty(),
            "the cognify run's rows are swept"
        );
        assert!(!harness.is_marked(data_id).await);
    }
    // Without incremental loading nothing is stamped, the indexing run
    // included (Python stamps an item only with incremental loading).
    let status: Option<String> = cognee_database::ops::data::get_data(&harness.db, bad)
        .await
        .expect("read the data row")
        .and_then(|data| data.pipeline_status);
    assert!(
        status
            .as_deref()
            .is_none_or(|status| !status.contains(INDEXING_PIPELINE_NAME)),
        "{status:?}"
    );
}

/// Off (Python's `EARLY_CHUNK_INDEXING=false`): no indexing run, and a
/// failed document's chunks go with the rest of it.
#[tokio::test]
async fn off_the_failed_documents_chunks_go_with_it() {
    let mut harness = Harness::new().await;
    let first = harness.add_file("Alice works at Acme.").await;
    let bad = harness
        .add_file("Bob FAILMARKER keeps his notes here.")
        .await;

    failed_report(
        harness
            .run(&extraction_config().with_failure_stop(FailureStop::RunToEnd))
            .await,
        "the failed document fails the run",
    );

    let texts = chunk_search(&harness, "notes").await;
    assert!(texts.iter().any(|t| t.contains("Alice")), "{texts:?}");
    assert!(!texts.iter().any(|t| t.contains("Bob")), "{texts:?}");
    assert!(harness.is_marked(first).await);
    assert!(!harness.graph_node_id_set().await.contains(&bad.to_string()));
    assert!(
        run_trail(&harness)
            .await
            .iter()
            .all(|(pipeline, _)| pipeline != INDEXING_PIPELINE_NAME),
        "no indexing run"
    );
}

/// A run that succeeds stores the same thing either way, and embeds each
/// chunk once: the cognify run finds the indexed chunks' vectors and does
/// not embed them again (Python `find_indexed_chunks`). With
/// `incremental_loading` each indexed document is stamped under
/// `indexing_pipeline`, as Python stamps it.
#[tokio::test]
async fn a_successful_run_embeds_each_chunk_once_and_stores_the_same_graph() {
    let mut on = Harness::new().await;
    let mut off = Harness::new().await;
    for harness in [&mut on, &mut off] {
        harness.add_file("Alice works at Acme.").await;
        harness.add_file("Bob works at Globex.").await;
    }
    let on_result = on
        .run(&early(extraction_config()).with_retained_embeddings(true))
        .await
        .expect("on");
    let off_result = off
        .run(&extraction_config().with_retained_embeddings(true))
        .await
        .expect("off");

    assert_eq!(on_result.embedding_count, off_result.embedding_count);
    let chunk_vectors = |result: &cognee_cognify::CognifyResult| {
        result
            .embeddings
            .iter()
            .filter(|embedding| embedding.data_type == "DocumentChunk")
            .count()
    };
    assert_eq!(chunk_vectors(&on_result), 2, "each chunk embedded once");
    assert_eq!(chunk_vectors(&off_result), 2);
    // The data ids are random per harness, so the sizes are compared.
    assert_eq!(
        on.graph_node_id_set().await.len(),
        off.graph_node_id_set().await.len()
    );
    assert_eq!(
        on.ledger_nodes().await.len(),
        off.ledger_nodes().await.len()
    );
    assert_eq!(
        on.ledger_edges().await.len(),
        off.ledger_edges().await.len()
    );
    assert_eq!(
        on.vector_point_count().await,
        off.vector_point_count().await
    );
    assert_eq!(chunk_points(&on).await, 2);
    assert_eq!(
        run_trail(&on).await,
        vec![
            (
                COGNIFY_PIPELINE_STAMP_NAME.to_string(),
                PipelineRunStatus::Started
            ),
            (
                INDEXING_PIPELINE_NAME.to_string(),
                PipelineRunStatus::Started
            ),
            (
                INDEXING_PIPELINE_NAME.to_string(),
                PipelineRunStatus::Completed
            ),
            (
                COGNIFY_PIPELINE_STAMP_NAME.to_string(),
                PipelineRunStatus::Completed
            ),
        ]
    );
    for data in on.ledger_nodes().await {
        if data.node_type == "DocumentChunk" {
            let item = cognee_database::ops::data::get_data(&on.db, data.data_id)
                .await
                .unwrap()
                .unwrap();
            let status = item.pipeline_status.unwrap_or_default();
            assert!(status.contains(INDEXING_PIPELINE_NAME), "{status}");
        }
    }
}

/// An indexing failure under `FailFast` (Python's default
/// `RAISE_INCREMENTAL_LOADING_ERRORS=true`) stops indexing at the failed
/// document and fails the cognify run before any LLM call, as Python's
/// `run_tasks` cancels every other item once one raises. Under
/// `failed_items` the failed document is rolled back out of the indexing
/// run, the document indexed before it keeps its chunks (and its indexing
/// stamp), and the one after it is never indexed.
#[tokio::test]
async fn an_indexing_failure_under_fail_fast_fails_the_run_before_any_llm_call() {
    let mut harness = Harness::new().await;
    let first = harness.add_file("Alice works at Acme.").await;
    let second = harness.add_file("Bob works at Acme.").await;
    let third = harness.add_file("Carol works at Acme.").await;
    harness
        .vector_db
        .set_index_error_for_point(second, "the vector store is down for document 2");

    let llm = Arc::new(CountingLlm::new(8));
    let report = failed_report(
        harness
            .run_over(
                &early(extraction_config()).with_rollback_scope(RollbackScope::FailedItems),
                &[first, second, third],
                llm.clone(),
            )
            .await,
        "the indexing failure fails the run",
    );
    assert_eq!(llm.call_count(), 0, "nothing reached the LLM");
    assert_eq!(report.failed_items(), &BTreeSet::from([second]), "{report}");
    assert_eq!(report.entries()[0].stage, FailureStage::Persistence);
    assert!(report.entries()[0].error.contains("document 2"));
    assert_eq!(
        report.unreached_items(),
        &BTreeSet::from([first, third]),
        "{report}"
    );

    let texts = chunk_search(&harness, "works").await;
    assert!(texts.iter().any(|t| t.contains("Alice")), "{texts:?}");
    assert!(
        !texts.iter().any(|t| t.contains("Bob")),
        "the failed document's chunk is rolled back: {texts:?}"
    );
    assert!(
        !texts.iter().any(|t| t.contains("Carol")),
        "nothing is indexed after the failure: {texts:?}"
    );
    assert_eq!(chunk_points(&harness).await, 1, "only Alice's chunk");
    for data_id in [second, third] {
        assert!(
            ledger_runs(&harness, data_id, "DocumentChunk")
                .await
                .is_empty()
        );
    }
    for data_id in [first, second, third] {
        assert!(!harness.is_marked(data_id).await);
    }
    assert_eq!(
        indexing_stamped(&harness, &[first, second, third]).await,
        BTreeSet::from([first])
    );
    let trail = run_trail(&harness).await;
    assert!(
        trail.contains(&(
            INDEXING_PIPELINE_NAME.to_string(),
            PipelineRunStatus::Errored
        )),
        "{trail:?}"
    );
    assert_eq!(
        trail.last().unwrap(),
        &(
            COGNIFY_PIPELINE_STAMP_NAME.to_string(),
            PipelineRunStatus::Errored
        )
    );
}

/// Under `whole_run` an indexing failure rolls the whole indexing run back,
/// as Python's rollback keeps nothing when nothing is stamped: the document
/// indexed before the failure loses its chunks and its indexing stamp, and
/// indexing stops. Here the scope is set explicitly with
/// `incremental_loading` on, so the stamp is written and must be cleared.
#[tokio::test]
async fn an_indexing_failure_under_whole_run_sweeps_the_whole_indexing_run() {
    let mut harness = Harness::new().await;
    let first = harness.add_file("Alice works at Acme.").await;
    let second = harness.add_file("Bob works at Acme.").await;
    let third = harness.add_file("Carol works at Acme.").await;
    harness
        .vector_db
        .set_index_error_for_point(second, "the vector store is down for document 2");

    let llm = Arc::new(CountingLlm::new(8));
    let report = failed_report(
        harness
            .run_over(
                &early(extraction_config()).with_rollback_scope(RollbackScope::WholeRun),
                &[first, second, third],
                llm.clone(),
            )
            .await,
        "the indexing failure fails the run",
    );
    assert_eq!(llm.call_count(), 0, "nothing reached the LLM");
    assert_eq!(report.failed_items(), &BTreeSet::from([second]), "{report}");

    assert!(chunk_search(&harness, "works").await.is_empty());
    assert_eq!(
        chunk_points(&harness).await,
        0,
        "every indexed chunk is swept"
    );
    for data_id in [first, second, third] {
        assert!(
            ledger_runs(&harness, data_id, "DocumentChunk")
                .await
                .is_empty()
        );
        assert!(
            !harness
                .graph_node_id_set()
                .await
                .contains(&data_id.to_string())
        );
    }
    assert!(
        indexing_stamped(&harness, &[first, second, third])
            .await
            .is_empty(),
        "the swept document's indexing stamp is cleared"
    );
    let trail = run_trail(&harness).await;
    assert!(
        trail.contains(&(
            INDEXING_PIPELINE_NAME.to_string(),
            PipelineRunStatus::Errored
        )),
        "{trail:?}"
    );
}

/// Under `RunToEnd` (`RAISE_INCREMENTAL_LOADING_ERRORS=false`) an indexing
/// failure does not stop the run: the other documents are indexed and
/// extracted, and the cognify run saves the failed document itself (which
/// here fails again, on the same vector point).
#[tokio::test]
async fn an_indexing_failure_under_run_to_end_lets_the_run_go_on() {
    let mut harness = Harness::new().await;
    let first = harness.add_file("Alice works at Acme.").await;
    let second = harness.add_file("Bob works at Acme.").await;
    harness
        .vector_db
        .set_index_error_for_point(second, "the vector store is down for document 2");

    let report = failed_report(
        harness
            .run(
                &early(extraction_config())
                    .with_failure_stop(FailureStop::RunToEnd)
                    .with_rollback_scope(RollbackScope::FailedItems),
            )
            .await,
        "document 2 fails",
    );
    assert_eq!(report.failed_items(), &BTreeSet::from([second]), "{report}");
    assert!(harness.is_marked(first).await);
    let trail = run_trail(&harness).await;
    assert!(
        trail.contains(&(
            INDEXING_PIPELINE_NAME.to_string(),
            PipelineRunStatus::Errored
        )),
        "{trail:?}"
    );
}

/// Deleting a document whose extraction failed removes the chunks the
/// indexing run kept, with everything else it owns.
#[tokio::test]
async fn deleting_the_failed_document_removes_its_indexed_chunks() {
    let mut harness = Harness::new().await;
    harness.add_file("Alice works at Acme.").await;
    let bad = harness
        .add_file("Bob FAILMARKER keeps his notes here.")
        .await;
    failed_report(
        harness
            .run(&early(extraction_config()).with_failure_stop(FailureStop::RunToEnd))
            .await,
        "the failed document fails the run",
    );
    assert!(
        chunk_search(&harness, "notes")
            .await
            .iter()
            .any(|t| t.contains("Bob"))
    );

    DeleteService::new(
        Arc::clone(&harness.storage),
        harness.db.clone() as Arc<dyn DeleteDb>,
    )
    .with_graph_db(Arc::clone(&harness.graph_db) as _)
    .with_vector_db(Arc::clone(&harness.vector_db) as _)
    .execute(&DeleteRequest {
        scope: DeleteScope::DataInDataset {
            data_id: bad,
            dataset_id: harness.dataset_id,
            delete_dataset_if_empty: false,
        },
        mode: DeleteMode::Hard,
        memory_only: false,
    })
    .await
    .expect("delete the failed document");

    let texts = chunk_search(&harness, "notes").await;
    assert!(!texts.iter().any(|t| t.contains("Bob")), "{texts:?}");
    assert!(texts.iter().any(|t| t.contains("Alice")), "{texts:?}");
    assert!(!harness.graph_node_id_set().await.contains(&bad.to_string()));
}
