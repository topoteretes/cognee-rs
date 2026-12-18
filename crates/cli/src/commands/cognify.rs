use std::sync::Arc;

use cognee::cognify::{CognifyResult, FailureReport, cognify};
use cognee::database::{PipelineRunRepository, RelationalDb};
use cognee::models::Dataset;
use cognee::{ComponentManager, PipelineContext};
use tracing::{debug, info, warn};
use uuid::Uuid;

use crate::cli::CognifyArgs;
use crate::error::CliError;

/// The distinctive prefix every failure summary carries.
///
/// Named rather than inlined because it is the string an operator greps for
/// and the string the regression test asserts is *absent* after a clean run.
const FAILURE_SUMMARY_MARKER: &str = "cognify completed with failures";

/// How many failed data ids the summary lists before it switches to counting.
///
/// A run over 171 888 documents can fail thousands of them; the full set is on
/// in the returned `FailureReport` (the run row's `run_info` is Python's `{}`,
/// it does not carry them), so the console line only needs enough ids to start
/// with.
const FAILED_ID_PREVIEW: usize = 10;

/// Render the operator-facing summary of a run that tolerated failures.
///
/// `None` for a clean run — the caller prints nothing at all in that case, so
/// the success path keeps exactly the output it had before this existed.
///
/// The counts come straight from the [`FailureReport`] the pipeline returns,
/// which the sweep and the completion markers are also decided from. Nothing
/// here is recomputed.
pub fn format_failure_summary(dataset_name: &str, report: &FailureReport) -> Option<String> {
    if report.is_empty() {
        return None;
    }

    let failed = report.failed_items();
    let unreached = report.unreached_items();

    let ids = if failed.is_empty() {
        // No document was *failed* by what went wrong. Two ways to get here:
        // everything outstanding went unreached (an early stop), or every
        // recorded failure was a tolerated one — a summarization failure under
        // `tolerate_summarization_failures`, which is counted but fails
        // nothing. Saying "none" beats printing an empty list.
        "none".to_string()
    } else {
        let preview: Vec<String> = failed
            .iter()
            .take(FAILED_ID_PREVIEW)
            .map(Uuid::to_string)
            .collect();
        if failed.len() > FAILED_ID_PREVIEW {
            format!(
                "{} (first {} of {})",
                preview.join(", "),
                FAILED_ID_PREVIEW,
                failed.len()
            )
        } else {
            preview.join(", ")
        }
    };

    // Whether anything is actually left to redo (`failed ∪ unreached`,
    // non-empty), the same set the completion markers leave unmarked, so the
    // advice printed here cannot contradict what the next run will do.
    //
    // It matters because a report can be non-empty with nothing outstanding:
    // under `tolerate_summarization_failures` a failed summary is recorded but
    // fails no item, so every document still ends the run marked complete.
    // Telling an operator to re-run in that case would be advice that does
    // nothing — the completion markers make the next run a no-op.
    let advice = if failed.is_empty() && unreached.is_empty() {
        "No documents are outstanding; these failures were tolerated and a re-run would skip the dataset."
    } else {
        "Re-run cognify for this dataset to retry them."
    };

    Some(format!(
        "Dataset '{dataset_name}': {FAILURE_SUMMARY_MARKER} — {} document(s) failed, \
         {} never attempted, {} failure(s) recorded, chunk failure ratio {:.4}. \
         Failed data ids: {ids}. {advice}",
        failed.len(),
        unreached.len(),
        report.total(),
        report.chunk_failure_ratio(),
    ))
}

/// What one dataset's `cognify()` result means for the run-wide totals.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DatasetOutcome {
    /// The pipeline did work; its counts belong in the totals.
    Ran,
    /// The pipeline short-circuited on an already-complete dataset; every
    /// payload vector is empty and there is nothing to add.
    AlreadyComplete,
}

/// Print everything the console says about one dataset's `cognify()` result.
///
/// Split out of [`run`] so it can be driven without a live pipeline: the
/// per-dataset reporting used to be inline in `run()`'s loop, where deleting
/// the failure-summary `warn!` left the whole suite green (SDK-700 gap 1).
/// The `report_dataset_outcome_*` tests below capture the tracing events this
/// emits, so dropping the `warn!` — or the summary it carries — now fails a
/// named test.
fn report_dataset_outcome(dataset_name: &str, result: &CognifyResult) -> DatasetOutcome {
    // Gap 08-08: surface the short-circuit verdict (Python parity).
    if result.already_completed {
        if let Some(prior) = result.prior_pipeline_run_id {
            info!(
                "Dataset '{dataset_name}': already complete (prior pipeline_run_id={prior}); skipping cognify."
            );
        } else {
            info!("Dataset '{dataset_name}': already complete; skipping cognify.");
        }
        return DatasetOutcome::AlreadyComplete;
    }

    // A run that reaches here completed; the policy tolerated whatever
    // failed. Until now that verdict was visible only to an in-process
    // caller reading `result.failures`, so an operator had no way to
    // learn *which* documents were left behind short of reading
    // `pipeline_runs.run_info` out of the database by hand.
    if let Some(summary) = format_failure_summary(dataset_name, &result.failures) {
        warn!("{summary}");
    }

    debug!(
        "Dataset '{}' -> chunks={}, entities={}, edges={}, summaries={}, embeddings={}",
        dataset_name,
        result.chunks.len(),
        result.entities.len(),
        result.edges.len(),
        result.summaries.len(),
        result.embedding_count
    );
    DatasetOutcome::Ran
}

/// A failed `cognify()` as the CLI reports it. A collection of another vector
/// length (the error's own, or the one a failed run's report carries) is a
/// validation error worded as Python's `str()` of
/// `CollectionVectorLengthMismatchError`, remediation after `" Fix: "`, as
/// `recall` reports it; anything else failed the dataset's run.
pub(super) fn cognify_error(dataset_name: &str, error: cognee::cognify::CognifyError) -> CliError {
    match error.collection_length_mismatch() {
        Some(mismatch) => CliError::Validation(mismatch.python_str()),
        None => CliError::Runtime(format!(
            "Cognify execution failed for dataset '{dataset_name}': {error}"
        )),
    }
}

/// Refuse an `--ontology-file` list naming a file that does not exist,
/// before any work starts. Python's `cognee-cli cognify` does the same:
/// `Ontology file not found: <paths>`, exit code 1.
pub(crate) fn ensure_ontology_files_exist(ontology_file: Option<&str>) -> Result<(), CliError> {
    let Some(ontology_file) = ontology_file else {
        return Ok(());
    };
    if ontology_file.is_empty() {
        return Ok(());
    }
    let missing: Vec<String> = cognee::ontology_file_paths(ontology_file)
        .into_iter()
        .filter(|path| !path.is_file())
        .map(|path| path.display().to_string())
        .collect();
    if missing.is_empty() {
        Ok(())
    } else {
        Err(CliError::Runtime(format!(
            "Ontology file not found: {}",
            missing.join(", ")
        )))
    }
}

pub fn run(args: CognifyArgs, cm: Arc<ComponentManager>) -> Result<(), CliError> {
    ensure_ontology_files_exist(args.ontology_file.as_deref())?;
    let settings = cm.settings();
    // `None` all the way down selects the auto-calculation (Python `chunk_size=None`).
    let effective_chunk_size = args.chunk_size.or(settings.chunk_size);
    let effective_max_parallel = args
        .llm_max_parallel_requests
        .unwrap_or(settings.llm_max_parallel_requests)
        .max(1) as usize;
    let owner_id = Uuid::parse_str(&settings.default_user_id).map_err(|error| {
        CliError::Validation(format!(
            "Invalid default_user_id '{}': {error}",
            settings.default_user_id
        ))
    })?;

    if args.background {
        warn!(
            "Warning: --background is accepted for compatibility, but execution remains synchronous and in-process."
        );
    }

    let tenant_id = super::parse_tenant_id(args.tenant_id.as_deref())?;
    let requested_datasets = args.datasets.clone();

    // Every flag-derived setting, validated before any component is built.
    let flag_config = super::apply_ontology_mode_arg(
        super::apply_graph_schema_args(
            super::apply_chunker_arg(settings.cognify_config(), args.chunker)
                .with_chunk_size_opt(effective_chunk_size.map(|n| n as usize))
                .with_max_parallel_extractions(effective_max_parallel),
            &args.graph_schema,
        )?,
        &args.ontology_mode,
    );

    // `--extractor` is built only for a dataset with a standard item to
    // extract, so check it now: a typo fails even on a code-only run.
    cm.check_graph_extractor_selection(args.extractor.as_deref())
        .map_err(|error| {
            CliError::Runtime(format!("Graph extractor initialization failed: {error}"))
        })?;

    crate::teardown::run_command(Arc::clone(&cm), async {
        // Resolve datasets first (cheap) — fail early before initializing heavy components
        let database = cm
            .database()
            .await
            .map_err(|e| CliError::Runtime(format!("{e}")))?;

        let datasets =
            resolve_datasets(&*database, owner_id, tenant_id, requested_datasets).await?;

        let storage = cm
            .storage()
            .await
            .map_err(|e| CliError::Runtime(format!("{e}")))?;
        let graph_db = cm
            .graph_db()
            .await
            .map_err(|e| CliError::Runtime(format!("{e}")))?;
        let vector_db = cm
            .vector_db()
            .await
            .map_err(|e| CliError::Runtime(format!("{e}")))?;
        let embedding_engine = cm
            .embedding_engine()
            .await
            .map_err(|e| CliError::Runtime(format!("{e}")))?;
        let llm = cm
            .llm()
            .await
            .map_err(|e| CliError::Runtime(format!("{e}")))?;

        // `--ontology-file` overrides `ontology.file_path`; neither means none.
        let ontology_resolver = cm
            .ontology_resolver(args.ontology_file.as_deref())
            .await
            .map_err(|error| {
                CliError::Runtime(format!("Ontology initialization failed: {error}"))
            })?;

        let mut cognify_config = flag_config;
        // A transcriber that cannot be built fails only an audio document.
        if let Some(transcriber) = cm.cognify_transcriber().await {
            cognify_config = cognify_config.with_transcriber(transcriber);
        }
        // With the graph extractor, built on the first dataset whose items
        // take the standard route: only that route extracts. A dataset of
        // code projects needs neither the extractor nor the LLM it may need,
        // so a keyless deployment cognifies it (Python's `needs_llm` union
        // over the routes in play).
        let mut standard_config: Option<cognee::cognify::CognifyConfig> = None;

        let mut total_chunks = 0usize;
        let mut total_entities = 0usize;
        let mut total_edges = 0usize;
        let mut total_summaries = 0usize;
        let mut total_embeddings = 0usize;

        for dataset in &datasets {
            let dataset_name = &dataset.name;

            let data_items = cognee::database::DeleteDb::get_dataset_data(&*database, dataset.id)
                .await
                .map_err(|error| {
                    CliError::Runtime(format!(
                        "Failed to load data for dataset '{dataset_name}': {error}"
                    ))
                })?;

            if data_items.is_empty() {
                info!("Dataset '{dataset_name}': no data to cognify, skipping.");
                continue;
            }

            info!(
                "Dataset '{dataset_name}': cognifying {} data item(s)",
                data_items.len()
            );

            // Only what this run processes counts: items an earlier run
            // completed are skipped by `cognify()` and need no extractor.
            let needs_llm = cognee::cognify::rollback::pending_routes_need_llm(
                &*database,
                dataset.id,
                &data_items,
                cognify_config.incremental_loading,
            )
            .await
            .map_err(|error| {
                CliError::Runtime(format!(
                    "Failed to read completion markers for dataset '{dataset_name}': {error}"
                ))
            })?;
            let run_config = if needs_llm {
                let config = match standard_config.take() {
                    Some(config) => config,
                    // `graph_extraction.backend`: an unregistered kind fails
                    // here, before any extraction, rather than silently
                    // running the LLM extractor.
                    None => {
                        let graph_backend = cm
                            .graph_extractor(
                                args.extractor.as_deref(),
                                &serde_json::Value::String(String::new()),
                            )
                            .await
                            .map_err(|error| {
                                CliError::Runtime(format!(
                                    "Graph extractor initialization failed: {error}"
                                ))
                            })?;
                        let mut config = cognify_config.clone();
                        if let Some(backend) = graph_backend {
                            config = config.with_graph_backend(backend);
                            // A configured backend cannot serve `--graph-schema`.
                            super::validate_cognify_config(&config)?;
                        }
                        config
                    }
                };
                &*standard_config.insert(config)
            } else {
                &cognify_config
            };

            // OSS build has no DB-backed user lookup (there is no `users`
            // table), so `user_email` always falls back to `None`. `cognify()`
            // then uses `user_id.to_string()` as the provenance stamp.
            let user_email: Option<String> = None;

            let thread_pool: Arc<dyn cognee::core::CpuPool> = Arc::new(
                cognee::core::RayonThreadPool::with_default_threads().map_err(|e| {
                    CliError::Runtime(format!("failed to construct thread pool: {e}"))
                })?,
            );

            // Gap 08-07: persist the `pipeline_runs` trail so
            // CLI cognify shows up in `/api/v1/activity/pipeline-runs`.
            let pipeline_run_repo: Arc<dyn PipelineRunRepository> =
                Arc::clone(&database).pipeline_runs();

            let result = cognify(
                data_items,
                dataset.id,
                Some(owner_id),
                user_email,
                dataset.tenant_id,
                llm.clone(),
                Arc::clone(&storage),
                Arc::clone(&graph_db),
                Arc::clone(&vector_db),
                Arc::clone(&embedding_engine),
                Arc::clone(&database),
                pipeline_run_repo,
                thread_pool,
                Arc::clone(&ontology_resolver),
                run_config,
            )
            .await
            .map_err(|error| cognify_error(dataset_name, error))?;

            if report_dataset_outcome(dataset_name, &result) == DatasetOutcome::AlreadyComplete {
                continue;
            }

            total_chunks += result.chunks.len();
            total_entities += result.entities.len();
            total_edges += result.edges.len();
            total_summaries += result.summaries.len();
            total_embeddings += result.embedding_count;
        }

        info!(
            "Cognify completed. chunks={}, entities={}, edges={}, summaries={}, embeddings={}",
            total_chunks, total_entities, total_edges, total_summaries, total_embeddings
        );

        Ok(())
    })
}

/// The datasets a dataset-wide command (`cognify`) runs on, for
/// `owner_id` in `tenant_id` with **strict** tenant equality (`None` ⇔ a
/// tenant-less row).
///
/// - With names: one strict lookup each — Python resolves names to the
///   owner's datasets in the caller's tenant
///   (`cognee/modules/pipelines/operations/pipeline.py:103` →
///   `resolve_authorized_user_datasets.py:39` → `get_dataset_ids.py:29-34`,
///   all @37f788bd2). A miss is a validation error.
/// - Without names: the owner's datasets in `tenant_id` — Python falls back to
///   the user's authorized datasets, which are tenant-filtered
///   (`resolve_authorized_user_datasets.py:39-43`,
///   `get_all_user_permission_datasets.py:49-53` @37f788bd2).
pub(crate) async fn resolve_datasets(
    database: &dyn RelationalDb,
    owner_id: Uuid,
    tenant_id: Option<Uuid>,
    requested_datasets: Vec<String>,
) -> Result<Vec<Dataset>, CliError> {
    if requested_datasets.is_empty() {
        let datasets: Vec<Dataset> =
            cognee::database::IngestDb::list_datasets_by_owner(database, owner_id)
                .await
                .map_err(|error| {
                    CliError::Runtime(format!(
                        "Failed to list datasets for owner {owner_id}: {error}"
                    ))
                })?
                .into_iter()
                .filter(|dataset| dataset.tenant_id == tenant_id)
                .collect();
        if datasets.is_empty() {
            return Err(CliError::Validation(format!(
                "No datasets found for owner {owner_id}. Add data first or pass --datasets."
            )));
        }
        return Ok(datasets);
    }

    let mut datasets = Vec::with_capacity(requested_datasets.len());
    for dataset_name in &requested_datasets {
        let dataset = cognee::database::IngestDb::get_dataset_by_name_in_tenant(
            database,
            dataset_name,
            owner_id,
            tenant_id,
        )
        .await
        .map_err(|error| {
            CliError::Runtime(format!(
                "Failed to resolve dataset '{dataset_name}': {error}"
            ))
        })?
        .ok_or_else(|| {
            CliError::Validation(format!(
                "Dataset '{dataset_name}' was not found for owner {owner_id}"
            ))
        })?;
        datasets.push(dataset);
    }
    Ok(datasets)
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code — panics are acceptable failures"
)]
mod tests {
    //! SDK-700 gap 1: the per-dataset console reporting is wired, not just
    //! formatted. `cli_e2e.rs` pins what `format_failure_summary` renders;
    //! these pin that `report_dataset_outcome` actually emits it at `WARN`,
    //! by capturing the tracing events it produces.

    use std::sync::{Arc, Mutex};

    use cognee::cognify::{FailureStage, StageFailure};
    use tracing::field::{Field, Visit};
    use tracing::{Event, Level, Subscriber};
    use tracing_subscriber::Registry;
    use tracing_subscriber::layer::{Context, Layer, SubscriberExt};

    use super::*;

    /// A cognify that failed on a collection of another vector length prints
    /// Python's `str()` of `CollectionVectorLengthMismatchError` as a
    /// validation error; anything else stays the dataset's runtime failure.
    #[test]
    fn a_collection_length_mismatch_is_pythons_str() {
        let mismatch = cognee::cognee_vector::CollectionVectorLengthMismatch {
            collection: "Entity_name".to_string(),
            stored: 3,
            configured: 8,
        };
        match cognify_error(
            "docs",
            cognee::cognify::CognifyError::CollectionVectorLengthMismatch(mismatch.clone()),
        ) {
            CliError::Validation(message) => assert_eq!(message, mismatch.python_str()),
            other => panic!("expected Validation, got {other:?}"),
        }
        // A failed run whose report carries the mismatch reports it the same
        // way, not as the run's summary (`add-and-cognify` shares this).
        let mut report = cognee::cognify::FailureReport::default();
        report.record_error(
            StageFailure {
                stage: FailureStage::Persistence,
                data_id: Uuid::from_u128(1),
                chunk_id: None,
                error: "length mismatch".to_string(),
                fails_item: true,
            },
            &cognee::cognify::CognifyError::CollectionVectorLengthMismatch(mismatch.clone()),
        );
        match cognify_error(
            "docs",
            cognee::cognify::CognifyError::RunFailed {
                report: Box::new(report),
            },
        ) {
            CliError::Validation(message) => assert_eq!(message, mismatch.python_str()),
            other => panic!("expected Validation, got {other:?}"),
        }
        match cognify_error(
            "docs",
            cognee::cognify::CognifyError::StorageError("disk".to_string()),
        ) {
            CliError::Runtime(message) => assert_eq!(
                message,
                "Cognify execution failed for dataset 'docs': Storage error: disk"
            ),
            other => panic!("expected Runtime, got {other:?}"),
        }
    }

    /// Every event emitted while a capture is installed, as `(level, message)`.
    #[derive(Clone, Default)]
    struct Captured(Arc<Mutex<Vec<(Level, String)>>>);

    struct MessageVisitor(String);

    impl Visit for MessageVisitor {
        fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
            if field.name() == "message" {
                self.0 = format!("{value:?}");
            }
        }
    }

    impl<S: Subscriber> Layer<S> for Captured {
        fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
            let mut visitor = MessageVisitor(String::new());
            event.record(&mut visitor);
            self.0
                .lock()
                .unwrap()
                .push((*event.metadata().level(), visitor.0));
        }
    }

    /// Run `report_dataset_outcome` under a capturing subscriber.
    fn report_captured(
        dataset_name: &str,
        result: &CognifyResult,
    ) -> (DatasetOutcome, Vec<(Level, String)>) {
        let captured = Captured::default();
        let subscriber = Registry::default().with(captured.clone());
        let outcome = tracing::subscriber::with_default(subscriber, || {
            report_dataset_outcome(dataset_name, result)
        });
        let events = captured.0.lock().unwrap().clone();
        (outcome, events)
    }

    fn warnings(events: &[(Level, String)]) -> Vec<&str> {
        events
            .iter()
            .filter(|(level, _)| *level == Level::WARN)
            .map(|(_, message)| message.as_str())
            .collect()
    }

    #[test]
    fn report_dataset_outcome_warns_the_failure_summary_for_a_tolerated_failure() {
        let mut result = CognifyResult::empty();
        result.failures.record(StageFailure {
            stage: FailureStage::GraphExtraction,
            data_id: Uuid::from_u128(1),
            chunk_id: Some(Uuid::from_u128(0xC0FFEE)),
            error: "llm refused".to_string(),
            fails_item: true,
        });
        result.failures.note_totals(4, 8);
        let expected = format_failure_summary("papers", &result.failures)
            .expect("a recorded failure renders a summary");

        let (outcome, events) = report_captured("papers", &result);

        assert_eq!(outcome, DatasetOutcome::Ran);
        assert_eq!(
            warnings(&events),
            [expected.as_str()],
            "exactly one WARN, carrying the failure summary; got events: {events:?}"
        );
    }

    #[test]
    fn report_dataset_outcome_does_not_warn_for_a_clean_run() {
        let (outcome, events) = report_captured("papers", &CognifyResult::empty());

        assert_eq!(outcome, DatasetOutcome::Ran);
        assert!(
            warnings(&events).is_empty(),
            "a clean run must not warn; got events: {events:?}"
        );
        assert!(
            !events
                .iter()
                .any(|(_, message)| message.contains(FAILURE_SUMMARY_MARKER)),
            "a clean run leaked the failure marker: {events:?}"
        );
    }

    #[test]
    fn report_dataset_outcome_skips_an_already_complete_dataset() {
        let prior = Uuid::from_u128(0xABC);
        let (outcome, events) = report_captured("papers", &CognifyResult::already_completed(prior));

        assert_eq!(outcome, DatasetOutcome::AlreadyComplete);
        assert!(
            events.iter().any(|(level, message)| *level == Level::INFO
                && message.contains(&format!(
                    "Dataset 'papers': already complete (prior pipeline_run_id={prior})"
                ))),
            "the short-circuit verdict must be reported; got events: {events:?}"
        );
        assert!(
            warnings(&events).is_empty(),
            "an already-complete dataset has nothing to warn about: {events:?}"
        );
    }
}
