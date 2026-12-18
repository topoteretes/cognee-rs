use std::sync::Arc;

use cognee::add::AddPipeline;
use cognee::api::{
    RememberCodeParams, RememberContentType, RememberOptionCheck, remember, remember_code,
    validate_remember_options,
};
use cognee::core::RayonThreadPool;
use cognee::models::DataInput;
use cognee::ontology::OntologyResolver;
use cognee::session::SessionStore;
use cognee::{ComponentManager, PipelineContext};
use tracing::info;
use uuid::Uuid;

use crate::cli::RememberArgs;
use crate::error::CliError;

pub fn run(args: RememberArgs, cm: Arc<ComponentManager>) -> Result<(), CliError> {
    // `--dataset-name`, else the `default_dataset_name` setting (`main_dataset`
    // when it is blank).
    let dataset_name = args
        .dataset_name
        .clone()
        .unwrap_or_else(|| cm.settings().effective_default_dataset_name().to_owned());
    let settings = cm.settings();
    let owner_id = Uuid::parse_str(&settings.default_user_id).map_err(|error| {
        CliError::Validation(format!(
            "Invalid default_user_id '{}': {error}",
            settings.default_user_id
        ))
    })?;
    drop(settings);

    let tenant_id = super::parse_tenant_id(args.tenant_id.as_deref())?;

    // As in Python: a session-scoped remember never cognifies, so an explicit
    // extractor there is a mistake, not a no-op.
    if args.session_id.is_some() && args.extractor.is_some() {
        return Err(CliError::Validation(
            "--extractor is not supported with --session-id".to_string(),
        ));
    }

    let content_type = validate_remember_options(RememberOptionCheck {
        content_type: args.content_type.as_deref(),
        session_id: args.session_id.as_deref(),
        index_vectors: args.index_vectors.then_some(true),
        ..RememberOptionCheck::default()
    })
    .map_err(|error| CliError::Validation(error.to_string()))?;
    if content_type == Some(RememberContentType::Code) {
        if args.extractor.is_some() {
            // The code route runs enola only: no graph extractor to choose.
            return Err(CliError::Validation(
                "--extractor is not supported with --content-type code".to_string(),
            ));
        }
        return run_code(
            args.data,
            dataset_name,
            owner_id,
            tenant_id,
            args.index_vectors,
            cm,
        );
    }

    // `--no-improve` flips the default-on self-improvement (`improve`) pass.
    let self_improvement = !args.no_improve;

    let inputs = args
        .data
        .into_iter()
        .map(DataInput::from_string)
        .collect::<Vec<_>>();

    crate::teardown::run_command(Arc::clone(&cm), async {
        // `graph_extraction.backend`, resolved before any side effect: an
        // unregistered kind is an error, never a silent LLM-extractor run. A
        // session-scoped remember does not cognify, so it resolves none.
        let mut cognify_config =
            super::apply_ontology_mode_arg(cm.settings().cognify_config(), &args.ontology_mode);
        if args.session_id.is_none()
            && let Some(backend) = cm
                .graph_extractor(
                    args.extractor.as_deref(),
                    &serde_json::Value::String(String::new()),
                )
                .await
                .map_err(|error| {
                    CliError::Runtime(format!("Graph extractor initialization failed: {error}"))
                })?
        {
            cognify_config = cognify_config.with_graph_backend(backend);
        }

        let storage = cm
            .storage()
            .await
            .map_err(|e| CliError::Runtime(format!("{e}")))?;
        let database = cm
            .database()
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

        let thread_pool = Arc::new(
            RayonThreadPool::with_default_threads()
                .map_err(|e| CliError::Runtime(format!("Failed to build thread pool: {e}")))?,
        );

        // Read before the builder chain: the settings guard must not live
        // across its awaits.
        let repo_sources = cm.settings().repo_sources();
        let add_pipeline = Arc::new(
            AddPipeline::new(
                Arc::clone(&storage),
                Arc::clone(&database) as Arc<dyn cognee::database::IngestDb>,
            )
            .with_thread_pool(thread_pool)
            .with_graph_db(Arc::clone(&graph_db))
            .with_vector_db(Arc::clone(&vector_db))
            .with_database(Arc::clone(&database))
            .with_repo_sources(repo_sources)
            // Python runs its image and audio loaders at `add`.
            .with_loader_registry(cm.add_loader_registry().await),
        );

        // Session backing store/manager are only required by session-mode
        // remember (when `--session-id` is set); building them eagerly is cheap
        // and harmless in permanent mode.
        let session_store: Arc<dyn SessionStore> = cm
            .session_store()
            .await
            .map_err(|e| CliError::Runtime(format!("session store init failed: {e}")))?;
        let session_manager = Arc::new(cm.settings().session_manager(Arc::clone(&session_store)));

        // The configured ontology (`ontology.file_path`), as Python's
        // `remember()` cognifies with it; none configured is the no-op one.
        let ontology_resolver: Arc<dyn OntologyResolver> =
            cm.ontology_resolver(None).await.map_err(|error| {
                CliError::Runtime(format!("Ontology initialization failed: {error}"))
            })?;
        let cognify_config = Arc::new(cognify_config);

        let (improve_config, personalization, auto_feedback) = {
            let settings = cm.settings();
            (
                settings.auto_improve_config(),
                settings.preference_config(),
                settings.auto_feedback_enabled(),
            )
        };
        let result = remember(
            inputs,
            &dataset_name,
            args.session_id.as_deref(),
            self_improvement,
            owner_id,
            tenant_id,
            add_pipeline,
            llm,
            storage,
            graph_db,
            vector_db,
            embedding_engine,
            Some(Arc::clone(&database)),
            Some(session_store),
            Some(session_manager),
            ontology_resolver,
            cognify_config,
            improve_config,
            personalization,
            auto_feedback,
        )
        .await
        .map_err(remember_error)?;

        info!("{result}");

        Ok(())
    })
}

/// `remember --content-type code`: index each path, a local code repository,
/// as a code graph. Keyless: no LLM or graph extractor is built, and no
/// embedding engine unless `--index-vectors` asks for the code nodes to be
/// embedded.
fn run_code(
    data: Vec<String>,
    dataset_name: String,
    owner_id: Uuid,
    tenant_id: Option<Uuid>,
    index_vectors: bool,
    cm: Arc<ComponentManager>,
) -> Result<(), CliError> {
    let inputs = data.into_iter().map(DataInput::FilePath).collect();
    crate::teardown::run_command(Arc::clone(&cm), async {
        let runtime = |e: &dyn std::fmt::Display| CliError::Runtime(format!("{e}"));
        let storage = cm.storage().await.map_err(|e| runtime(&e))?;
        let database = cm.database().await.map_err(|e| runtime(&e))?;
        let graph_db = cm.graph_db().await.map_err(|e| runtime(&e))?;
        let vector_db = cm.vector_db().await.map_err(|e| runtime(&e))?;
        let thread_pool = Arc::new(
            RayonThreadPool::with_default_threads()
                .map_err(|e| CliError::Runtime(format!("Failed to build thread pool: {e}")))?,
        );
        // Read before the builder chain: the settings guard must not live
        // across its awaits.
        let repo_sources = cm.settings().repo_sources();
        let add_pipeline = Arc::new(
            AddPipeline::new(
                Arc::clone(&storage),
                Arc::clone(&database) as Arc<dyn cognee::database::IngestDb>,
            )
            .with_thread_pool(thread_pool)
            .with_graph_db(Arc::clone(&graph_db))
            .with_vector_db(Arc::clone(&vector_db))
            .with_database(Arc::clone(&database))
            // Remote repositories are cloned under `code_graph.clones_dir`.
            .with_repo_sources(repo_sources)
            // The configured registry, so `ingestion.max_extracted_bytes`
            // bounds what this path loads, as on every other `add`.
            .with_loader_registry(cm.add_loader_registry().await),
        );
        let cognify_config = Arc::new(cm.settings().cognify_config());
        let skip_connection_test = cm.settings().skip_connection_test;
        let embedding_engine = if index_vectors {
            Some(cm.embedding_engine().await.map_err(|e| runtime(&e))?)
        } else {
            None
        };
        let result = remember_code(RememberCodeParams {
            data: inputs,
            dataset_name,
            owner_id,
            tenant_id,
            dataset_id: None,
            node_set: None,
            repo_credentials: None,
            index_vectors,
            embedding_engine,
            skip_connection_test,
            raise_on_error: true,
            add_pipeline,
            storage,
            graph_db,
            vector_db,
            db: database,
            cognify_config,
        })
        .await
        .map_err(remember_error)?;

        info!("{result}");
        for item in &result.items {
            info!(
                "code repository {} -> data id {}, pipeline run {}",
                item.path.as_deref().unwrap_or_default(),
                item.id.map(|id| id.to_string()).unwrap_or_default(),
                item.pipeline_run_id
                    .map(|id| id.to_string())
                    .unwrap_or_default()
            );
        }

        Ok(())
    })
}

/// A failed `remember()` or `remember_code()` as the CLI reports it. A
/// collection of another vector length (the lib keeps it typed, also when a
/// failed cognify run's report carries it) is a validation error worded as
/// Python's `str()` of `CollectionVectorLengthMismatchError` (remediation
/// after `" Fix: "`), as `recall` and `cognify` report it; anything else
/// failed the remember.
fn remember_error(error: cognee::api::ApiError) -> CliError {
    match error {
        cognee::api::ApiError::CollectionVectorLengthMismatch(mismatch) => {
            CliError::Validation(mismatch.python_str())
        }
        other => CliError::Runtime(format!("Remember failed: {other}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collection_length_mismatches_are_validation_errors() {
        let mismatch = cognee::cognee_vector::CollectionVectorLengthMismatch {
            collection: "Entity_name".to_string(),
            stored: 3,
            configured: 2,
        };
        match remember_error(cognee::api::ApiError::CollectionVectorLengthMismatch(
            mismatch.clone(),
        )) {
            CliError::Validation(message) => {
                assert_eq!(message, mismatch.python_str());
                assert!(message.contains(" (Status code: 409) Fix: "), "{message}");
            }
            other => panic!("expected a validation error, got {other:?}"),
        }
        match remember_error(cognee::api::ApiError::Cognify("boom".to_string())) {
            CliError::Runtime(message) => {
                assert!(message.starts_with("Remember failed: "), "{message}")
            }
            other => panic!("expected a runtime error, got {other:?}"),
        }
    }

    /// A failed cognify run whose report carries the mismatch reaches the
    /// CLI typed through `ApiError::from_cognify`, so it prints the same.
    #[test]
    fn a_run_failed_report_carrying_a_mismatch_is_a_validation_error() {
        let mismatch = cognee::cognee_vector::CollectionVectorLengthMismatch {
            collection: "TextSummary_text".to_string(),
            stored: 4,
            configured: 8,
        };
        let mut report = cognee::cognify::FailureReport::default();
        report.record_error(
            cognee::cognify::StageFailure {
                stage: cognee::cognify::FailureStage::Persistence,
                data_id: Uuid::from_u128(1),
                chunk_id: None,
                error: "length mismatch".to_string(),
                fails_item: true,
            },
            &cognee::cognify::CognifyError::CollectionVectorLengthMismatch(mismatch.clone()),
        );
        let api = cognee::api::ApiError::from_cognify(cognee::cognify::CognifyError::RunFailed {
            report: Box::new(report),
        });
        match remember_error(api) {
            CliError::Validation(message) => assert_eq!(message, mismatch.python_str()),
            other => panic!("expected a validation error, got {other:?}"),
        }
    }
}
