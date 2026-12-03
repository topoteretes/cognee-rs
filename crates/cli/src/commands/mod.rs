pub mod add;
pub mod add_and_cognify;
#[cfg(feature = "bench")]
pub mod bench;
/// Peak-RSS sampling for the `bench` subcommand's memory report (SDK-507).
/// Gated with `bench` rather than `profiling`: unlike the flamegraph layer this
/// costs one syscall per phase, so it is always on for a bench run.
#[cfg(feature = "bench")]
pub mod bench_rss;
#[cfg(feature = "profiling")]
pub mod bench_telemetry;
pub mod cognify;
pub mod config;
pub mod delete;
pub mod edge_reindex;
pub mod export;
pub mod forget;
pub mod improve;
pub mod recall;
pub mod remember;
pub mod run_sequence;
pub mod search;
pub mod update;
pub mod vector_reindex;
#[cfg(feature = "visualization")]
pub mod visualize;

use std::sync::Arc;

use cognee::database::{DeleteDb, PipelineRunRepository};
use cognee::delete::DeleteService;
use cognee::{ComponentManager, PipelineContext};

use crate::error::CliError;

/// Parse an optional `--tenant-id` flag — the one parser every command
/// (`add`, `remember`, `improve`, `forget`, `search`, `recall`, `cognify`,
/// `add-and-cognify`, `delete`) uses.
///
/// The tenant is applied by strict equality wherever a dataset is looked up
/// (search/recall scoping, `forget --dataset-name`): data written with
/// `--tenant-id T` is reachable only with the same `--tenant-id T`, and a
/// command without the flag reaches only tenant-less data (Python `get_dataset_ids.py:34`,
/// `get_all_user_permission_datasets.py:49-53` @37f788bd2).
pub fn parse_tenant_id(raw: Option<&str>) -> Result<Option<uuid::Uuid>, CliError> {
    raw.map(uuid::Uuid::parse_str)
        .transpose()
        .map_err(|error| CliError::Validation(format!("Invalid --tenant-id: {error}")))
}

/// Apply `--chunker` to `cfg`: the flag, when given, overrides the configured
/// `chunk_strategy`; without it the setting stands. Shared by `cognify` and
/// `add-and-cognify`.
pub(crate) fn apply_chunker_arg(
    cfg: cognee::cognify::CognifyConfig,
    chunker: Option<crate::cli::ChunkerArg>,
) -> cognee::cognify::CognifyConfig {
    match chunker {
        Some(arg) => cfg.with_chunk_strategy(arg.into()),
        None => cfg,
    }
}

/// `cfg` with `--ontology-mode`, when given, overriding `ontology.mode`.
pub(crate) fn apply_ontology_mode_arg(
    cfg: cognee::cognify::CognifyConfig,
    args: &crate::cli::OntologyModeArgs,
) -> cognee::cognify::CognifyConfig {
    match args.ontology_mode {
        Some(mode) => cfg.with_ontology_mode(mode.into()),
        None => cfg,
    }
}

/// Apply `--graph-schema` / `--graph-spec` / `--chunk-attachment` to `cfg`
/// and validate the result — the step `cognify` and `add-and-cognify` run
/// before building any component, so a bad flag fails fast with exit code 2.
///
/// The schema file is parsed by [`cognee::cognify::parse_graph_schema`] (`{}`
/// is the default model); a spec file is compiled into a schema by
/// [`cognee::cognify::graph_schema_from_spec_value`] (clap rejects both flags
/// together). The schema is compiled by `CognifyConfig::validate`, which also
/// rejects `--chunk-attachment` without `--graph-schema`.
pub(crate) fn apply_graph_schema_args(
    mut cfg: cognee::cognify::CognifyConfig,
    args: &crate::cli::GraphSchemaArgs,
) -> Result<cognee::cognify::CognifyConfig, CliError> {
    if let Some(path) = &args.graph_schema {
        let text = std::fs::read_to_string(path).map_err(|error| {
            CliError::Validation(format!(
                "Cannot read --graph-schema {}: {error}",
                path.display()
            ))
        })?;
        cfg.graph_schema = cognee::cognify::parse_graph_schema(&serde_json::Value::String(text))
            .map_err(|error| {
                CliError::Validation(format!(
                    "Invalid --graph-schema {}: {error}",
                    path.display()
                ))
            })?;
    }
    if let Some(path) = &args.graph_spec {
        let text = std::fs::read_to_string(path).map_err(|error| {
            CliError::Validation(format!(
                "Cannot read --graph-spec {}: {error}",
                path.display()
            ))
        })?;
        let schema =
            cognee::cognify::graph_schema_from_spec_value(&serde_json::Value::String(text))
                .map_err(|error| {
                    CliError::Validation(format!(
                        "Invalid --graph-spec {}: {error}",
                        path.display()
                    ))
                })?;
        cfg.graph_schema = Some(schema);
    }
    if let Some(attachment) = args.chunk_attachment {
        cfg = cfg.with_chunk_attachment(attachment.into());
    }
    validate_cognify_config(&cfg)?;
    Ok(cfg)
}

/// `CognifyConfig::validate` as a CLI validation error (exit code 2).
pub(crate) fn validate_cognify_config(
    cfg: &cognee::cognify::CognifyConfig,
) -> Result<(), CliError> {
    cfg.validate()
        .map_err(|error| CliError::Validation(format!("Invalid cognify options: {error}")))
}

/// Build the `DeleteService` shared by every deletion path in the CLI.
///
/// `delete`, `forget` and the `bench` dataset-delete phase must wire the same
/// backends or they stop doing (and, for the benchmark, measuring) the same
/// thing. Two parts are easy to omit and quietly change behaviour:
///
/// - the graph and vector backends — without them a deletion drops relational
///   rows only, which for the benchmark would turn a populated-dataset delete
///   into a metadata-row delete;
/// - the pipeline-runs repository — without it a deletion writes no `forget`
///   change row (Python's forget operation row), so an improve stage
///   watermark would not see the delete. A deletion writes no `INITIATED`
///   reset row (Python stopped writing one in `dc0b4ad6a`).
pub(crate) async fn build_delete_service(
    cm: &Arc<ComponentManager>,
) -> Result<DeleteService, CliError> {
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

    let pipeline_run_repo: Arc<dyn PipelineRunRepository> = Arc::clone(&database).pipeline_runs();

    let service = DeleteService::new(storage, database as Arc<dyn DeleteDb>)
        .with_graph_db(graph_db)
        .with_vector_db(vector_db)
        .with_pipeline_run_repo(pipeline_run_repo);
    // Per-dataset storage (`ENABLE_BACKEND_ACCESS_CONTROL`): deleting a
    // dataset drops its own databases.
    Ok(
        match cm
            .dataset_storage()
            .await
            .map_err(|e| CliError::Runtime(format!("{e}")))?
        {
            Some(dataset_storage) => service.with_dataset_storage(dataset_storage),
            None => service,
        },
    )
}

#[cfg(test)]
mod tests {
    use super::apply_ontology_mode_arg;
    use crate::cli::{OntologyModeArg, OntologyModeArgs};
    use cognee::cognify::{CognifyConfig, OntologyMode};

    /// No `--ontology-mode` keeps the configured `ontology.mode`; a given one
    /// replaces it (SDK-1064 O6).
    #[test]
    fn ontology_mode_arg_overrides_only_when_given() {
        let configured = CognifyConfig::default().with_ontology_mode(OntologyMode::Strict);
        let absent = OntologyModeArgs::default();
        assert_eq!(
            apply_ontology_mode_arg(configured.clone(), &absent).ontology_mode,
            OntologyMode::Strict
        );
        assert_eq!(
            apply_ontology_mode_arg(CognifyConfig::default(), &absent).ontology_mode,
            OntologyMode::Annotate
        );

        for (arg, mode) in [
            (OntologyModeArg::Strict, OntologyMode::Strict),
            (OntologyModeArg::Annotate, OntologyMode::Annotate),
        ] {
            let given = OntologyModeArgs {
                ontology_mode: Some(arg),
            };
            assert_eq!(
                apply_ontology_mode_arg(CognifyConfig::default(), &given).ontology_mode,
                mode
            );
            assert_eq!(
                apply_ontology_mode_arg(configured.clone(), &given).ontology_mode,
                mode
            );
        }
    }
}
