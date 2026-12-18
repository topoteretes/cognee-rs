use std::sync::Arc;

use cognee::add::AddPipeline;
use cognee::cognify::cognify;
use cognee::database::{IngestDb, PipelineRunRepository};
use cognee::models::DataInput;
use cognee::{ComponentManager, PipelineContext};
use tracing::info;
use uuid::Uuid;

use crate::cli::AddAndCognifyArgs;
use crate::error::CliError;

pub fn run(args: AddAndCognifyArgs, cm: Arc<ComponentManager>) -> Result<(), CliError> {
    super::cognify::ensure_ontology_files_exist(args.ontology_file.as_deref())?;
    // `--dataset-name`, else the `default_dataset_name` setting (`main_dataset`
    // when it is blank).
    let dataset_name = args
        .dataset_name
        .clone()
        .unwrap_or_else(|| cm.settings().effective_default_dataset_name().to_owned());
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
    let summarization_model = cm.settings().summarization_model.clone();
    // One tenant for the add and the lookup: Python creates/resolves the
    // dataset in the caller's tenant (`create_dataset.py:16-22@37f788bd2`).
    let tenant_id = super::parse_tenant_id(args.tenant_id.as_deref())?;

    // Every flag-derived setting, validated before anything is added.
    let flag_config = super::apply_ontology_mode_arg(
        super::apply_graph_schema_args(
            super::apply_chunker_arg(settings.cognify_config(), args.chunker)
                .with_chunk_size_opt(effective_chunk_size.map(|n| n as usize))
                .with_max_parallel_extractions(effective_max_parallel)
                .with_summarization(!summarization_model.is_empty()),
            &args.graph_schema,
        )?,
        &args.ontology_mode,
    );

    crate::teardown::run_command(Arc::clone(&cm), async {
        // `graph_extraction.backend`, resolved before the add: an unregistered
        // kind must not get the documents ingested by a call that was always
        // going to fail (nor silently fall back to the LLM extractor).
        cm.check_graph_extractor_selection(args.extractor.as_deref())
            .map_err(|error| {
                CliError::Runtime(format!("Graph extractor initialization failed: {error}"))
            })?;
        // Built now, so a backend that cannot be built or cannot serve
        // `--graph-schema` fails before the add. Only the keyless `auto`
        // default that finds nothing to resolve to (no LLM, no keyless
        // extractor) is deferred: it is fatal only when an added item takes
        // the standard route, since a code project needs neither the
        // extractor nor the LLM (Python's `needs_llm` union over the routes
        // in play), as `cli cognify` decides.
        let mut cognify_config = flag_config;
        let graph_backend_error = match cm
            .graph_extractor(
                args.extractor.as_deref(),
                &serde_json::Value::String(String::new()),
            )
            .await
        {
            Ok(Some(backend)) => {
                cognify_config = cognify_config.with_graph_backend(backend);
                super::validate_cognify_config(&cognify_config)?;
                None
            }
            Ok(None) => None,
            // Deferred only while an input may take a code route: a call
            // whose every input is a document would need it, so it is refused
            // before anything is stored.
            Err(error)
                if cm
                    .resolve_graph_extractor(args.extractor.as_deref(), &|_| false)
                    .from_auto
                    && args.data.iter().any(|data| {
                        cognee::add::code_repo::may_need_no_graph_extractor(
                            &DataInput::from_string(data.clone()),
                        )
                    }) =>
            {
                Some(error)
            }
            Err(error) => {
                return Err(CliError::Runtime(format!(
                    "Graph extractor initialization failed: {error}"
                )));
            }
        };

        let database = cm
            .database()
            .await
            .map_err(|e| CliError::Runtime(format!("{e}")))?;
        let storage = cm
            .storage()
            .await
            .map_err(|e| CliError::Runtime(format!("{e}")))?;

        // ── Add ──────────────────────────────────────────────────────────────
        let graph_db_for_add = cm
            .graph_db()
            .await
            .map_err(|e| CliError::Runtime(format!("{e}")))?;
        let vector_db_for_add = cm
            .vector_db()
            .await
            .map_err(|e| CliError::Runtime(format!("{e}")))?;
        let thread_pool_for_add = Arc::new(
            cognee::core::RayonThreadPool::with_default_threads()
                .map_err(|e| CliError::Runtime(format!("Failed to build thread pool: {e}")))?,
        );
        // Gap 08-07: persist the `pipeline_runs` trail through
        // both phases.
        let pipeline_run_repo: Arc<dyn PipelineRunRepository> =
            Arc::clone(&database).pipeline_runs();

        // Run-ownership markers for startup recovery, as every Python run holds.
        let run_ownership_dir = cm.settings().run_ownership_dir();
        // Read before the builder chain: the settings guard must not live
        // across its awaits.
        let repo_sources = cm.settings().repo_sources();
        let ingest = AddPipeline::new(Arc::clone(&storage), database.clone() as Arc<dyn IngestDb>)
            .with_thread_pool(thread_pool_for_add)
            .with_graph_db(graph_db_for_add)
            .with_vector_db(vector_db_for_add)
            .with_database(Arc::clone(&database))
            .with_pipeline_run_repo(Arc::clone(&pipeline_run_repo))
            .with_run_ownership_dir(run_ownership_dir)
            // A GitHub/GitLab repository URL is cloned (`code_graph.clones_dir`).
            .with_repo_sources(repo_sources)
            // Python runs its image and audio loaders at `add`.
            .with_loader_registry(cm.add_loader_registry().await)
            // A code project's documents need an LLM (Python `resolve_code_repository`).
            .with_llm_available(
                cm.llm_available()
                    .await
                    .map_err(|e| CliError::Runtime(format!("{e}")))?,
            );

        let inputs = args
            .data
            .into_iter()
            .map(DataInput::from_string)
            .collect::<Vec<_>>();

        let added_data = ingest
            .add(inputs, &dataset_name, owner_id, tenant_id)
            .await
            .map_err(|error| CliError::Runtime(format!("Add operation failed: {error}")))?;

        info!(
            "Success: Added {} item(s) to dataset '{}'.",
            added_data.len(),
            dataset_name
        );

        if added_data.is_empty() {
            info!("No new data to cognify.");
            return Ok(());
        }

        // ── Cognify only the newly-added items ──────────────────────────────
        let dataset = cognee::database::IngestDb::get_dataset_by_name_in_tenant(
            &*database,
            &dataset_name,
            owner_id,
            tenant_id,
        )
        .await
        .map_err(|error| {
            CliError::Runtime(format!(
                "Failed to resolve dataset '{}': {error}",
                dataset_name
            ))
        })?
        .ok_or_else(|| {
            CliError::Validation(format!(
                "Dataset '{}' was not found for owner {}",
                dataset_name, owner_id
            ))
        })?;

        if let Some(error) = graph_backend_error {
            let needs_llm = cognee::cognify::rollback::pending_routes_need_llm(
                &*database,
                dataset.id,
                &added_data,
                cognify_config.incremental_loading,
            )
            .await
            .map_err(|error| {
                CliError::Runtime(format!(
                    "Failed to read completion markers for dataset '{dataset_name}': {error}"
                ))
            })?;
            if needs_llm {
                return Err(CliError::Runtime(format!(
                    "Graph extractor initialization failed: {error}"
                )));
            }
        }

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

        // A transcriber that cannot be built fails only an audio document.
        if let Some(transcriber) = cm.cognify_transcriber().await {
            cognify_config = cognify_config.with_transcriber(transcriber);
        }

        info!(
            "Cognifying {} new data item(s) in dataset '{}'",
            added_data.len(),
            dataset_name
        );

        // OSS build has no DB-backed user lookup (there is no `users`
        // table), so `user_email` always falls back to `None`. `cognify()` then
        // uses `user_id.to_string()` as the provenance stamp.
        let user_email: Option<String> = None;

        let thread_pool: Arc<dyn cognee::core::CpuPool> = Arc::new(
            cognee::core::RayonThreadPool::with_default_threads()
                .map_err(|e| CliError::Runtime(format!("failed to construct thread pool: {e}")))?,
        );

        let result = cognify(
            added_data,
            dataset.id,
            Some(owner_id),
            user_email,
            None,
            llm,
            storage,
            graph_db,
            vector_db,
            embedding_engine,
            Arc::clone(&database),
            pipeline_run_repo,
            thread_pool,
            ontology_resolver,
            &cognify_config,
        )
        .await
        // A collection of another vector length reports as `cognify` does:
        // Python's `str()` of `CollectionVectorLengthMismatchError`.
        .map_err(|error| super::cognify::cognify_error(&dataset_name, error))?;

        info!(
            "Cognify completed. chunks={}, entities={}, edges={}, summaries={}, embeddings={}",
            result.chunks.len(),
            result.entities.len(),
            result.edges.len(),
            result.summaries.len(),
            result.embedding_count
        );

        Ok(())
    })
}
