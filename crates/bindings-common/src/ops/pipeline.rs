//! Shared async pipeline operations: `add`, `cognify`, `add_and_cognify`.
//!
//! These functions contain the pure-Rust async logic that is shared between
//! every language binding surface (C API, Neon JS, Python). Each function takes
//! a [`HandleState`] reference and `serde_json::Value` arguments, performs the
//! operation against the underlying cognee pipelines, and returns a
//! `serde_json::Value` result (or an [`SdkError`]).
//!
//! The binding-specific wrappers (C string parsing, Neon JS promise settling,
//! Python `future_into_py`, etc.) live in the individual binding crates and
//! call through to these shared functions.
//!
//! ## Input marshalling
//!
//! `DataInput`'s derived serde is **externally tagged** (`{"Text":"…"}`),
//! which is **not** the `{ type, … }` discriminated union we expose to bindings,
//! so inputs are marshalled explicitly via [`crate::wire::marshal_inputs`].
//! Supported variants: `text`, `file`, `url`, `binary` (`name` required).
//! `s3` and recursive `dataItem` return [`SdkError::Unsupported`].
//!
//! ## Graph backend selection
//!
//! `cognify`/`add_and_cognify` opts may carry `"graphBackend"` — either a kind
//! string or `{"kind": …, …}` — naming a [`ChunkGraphExtractor`] to use instead
//! of the LLM fact extractor. The name is resolved through
//! [`crate::graph_backend`], which nothing in this repository registers into, so
//! the key is unservable here and any use of it is an error rather than a quiet
//! fall back to the LLM. See that module for how an out-of-tree backend crate
//! plugs itself in.
//!
//! [`ChunkGraphExtractor`]: cognee::cognify::ChunkGraphExtractor
//!
//! ## Result marshalling
//!
//! `Data` is `Serialize` and crosses back directly. `CognifyResult` is **not**
//! `Serialize` (it carries non-serialisable internal fields), so its JSON is
//! hand-built via the shared [`crate::wire::cognify_result_json`] helper.

use std::collections::HashSet;

use serde_json::json;
use uuid::Uuid;

use cognee::cognify::cognify as cognee_cognify;
use cognee::models::{Data, Dataset};

use crate::graph_backend::{
    check_graph_backend_before_add, graph_backend_from_opts, selected_graph_backend,
};
use crate::wire::{cognify_result_json, data_records_json, marshal_inputs};
use crate::{CogneeServices, HandleState, SdkError};

// ---------------------------------------------------------------------------
// opts parsing.
// ---------------------------------------------------------------------------

/// Parse an optional `tenant` UUID string out of an `opts` object.
///
/// Absent or `null` is `None` — the single-tenant default. A *present* value
/// that is not a UUID string is an error, never silently `None`: this used to
/// `and_then(as_str)`, so `{"tenant": 123}` dropped the tenant and the call
/// ran unscoped. On the write side that files a row under the wrong tenant; on
/// the retrieval side it lets a `datasets` name resolve to another tenant's
/// same-named row. Failing loudly is the only safe direction.
pub fn opts_tenant(opts: &serde_json::Value) -> Result<Option<Uuid>, SdkError> {
    let Some(value) = opts.get("tenant") else {
        return Ok(None);
    };
    if value.is_null() {
        return Ok(None);
    }
    let raw = value.as_str().ok_or_else(|| {
        SdkError::Validation(format!("`tenant` must be a UUID string, got {value}"))
    })?;
    Uuid::parse_str(raw)
        .map(Some)
        .map_err(|e| SdkError::Validation(format!("invalid `tenant` UUID: {e}")))
}

/// Every key the `cognify` / `add_and_cognify` opts are read for.
///
/// `graphModel` is an alias of `graphSchema` under Python's argument name.
/// `graphSpec` is the same custom graph model written in the spec DSL
/// (Python `cognee.low_level.GraphSchemaSpec`), compiled into a `graphSchema`.
/// `earlyChunkIndexing` is Python's `cognify(early_chunk_indexing=...)`: it
/// overrides the `cognify.early_chunk_indexing` setting for one call.
pub const COGNIFY_OPT_KEYS: &[&str] = &[
    "tenant",
    "chunkSize",
    "chunkOverlap",
    "summarization",
    "graphBackend",
    "extractor",
    "graphSchema",
    "graphModel",
    "graphSpec",
    "chunkAttachment",
    "earlyChunkIndexing",
    "ontologyMode",
];

/// The keys of a cognify `opts` object that nothing reads, sorted.
///
/// Python's `cognify()` takes `**kwargs` and forwards the unknown ones into the
/// extraction LLM call rather than raising, so an unknown key is a warning
/// here (see [`apply_cognify_opts`]), not an error: upstream scripts pass
/// arguments this port has no use for (`run_in_background`, `user`, …).
#[must_use]
pub fn unknown_cognify_opts(opts: &serde_json::Value) -> Vec<String> {
    let Some(map) = opts.as_object() else {
        return Vec::new();
    };
    let mut unknown: Vec<String> = map
        .keys()
        .filter(|key| !COGNIFY_OPT_KEYS.contains(&key.as_str()))
        .cloned()
        .collect();
    unknown.sort();
    unknown
}

/// The value under `key`, with an explicit `null` read as absent (Python
/// callers pass `chunk_size=None` and friends for "unset").
fn opt_value<'a>(opts: &'a serde_json::Value, key: &str) -> Option<&'a serde_json::Value> {
    opts.get(key).filter(|value| !value.is_null())
}

/// A non-negative integer option. A present value of any other shape is an
/// error: it used to be dropped without a word.
fn opt_usize(opts: &serde_json::Value, key: &str) -> Result<Option<usize>, SdkError> {
    let Some(value) = opt_value(opts, key) else {
        return Ok(None);
    };
    value
        .as_u64()
        .and_then(|n| usize::try_from(n).ok())
        .map(Some)
        .ok_or_else(|| {
            SdkError::Validation(format!(
                "`{key}` must be a non-negative integer, got {value}"
            ))
        })
}

/// A boolean option; a present non-boolean is an error.
pub(crate) fn opt_bool(opts: &serde_json::Value, key: &str) -> Result<Option<bool>, SdkError> {
    let Some(value) = opt_value(opts, key) else {
        return Ok(None);
    };
    value
        .as_bool()
        .map(Some)
        .ok_or_else(|| SdkError::Validation(format!("`{key}` must be a boolean, got {value}")))
}

/// Apply the cognify `opts` (everything but `graphBackend`, which needs the
/// async registry) on top of `cfg`.
///
/// Every known key is type-checked: a present value of the wrong shape is a
/// [`SdkError::Validation`] rather than a silent no-op. An unknown key is
/// ignored here; [`check_cognify_opts`], which every public cognify op runs
/// first, logs it as a warning exactly once (see [`unknown_cognify_opts`]),
/// so the second application in [`cognify_config_with_opts`] does not repeat
/// it. `graphSchema` (alias
/// `graphModel`) takes a JSON Schema object or a string holding one;
/// `graphSpec` takes a spec-DSL object or a string holding one, compiled by
/// [`cognee::cognify::graph_schema_from_spec_value`]; `chunkAttachment` takes `"direct"` or `"all"`;
/// `earlyChunkIndexing` takes a boolean. The combination is checked
/// by [`cognee::cognify::CognifyConfig::validate`], which the callers run.
///
/// # Errors
/// [`SdkError::Validation`] for non-object opts, a wrongly-typed value, more
/// than one of `graphSchema` / `graphModel` / `graphSpec`, a graph schema that
/// is not an object, an invalid spec, or a `chunkAttachment` outside
/// `"direct"` / `"all"`.
pub fn apply_cognify_opts(
    mut cfg: cognee::cognify::CognifyConfig,
    opts: &serde_json::Value,
) -> Result<cognee::cognify::CognifyConfig, SdkError> {
    if !(opts.is_null() || opts.is_object()) {
        return Err(SdkError::Validation(format!(
            "cognify options must be an object, got {opts}"
        )));
    }
    if let Some(n) = opt_usize(opts, "chunkSize")? {
        cfg = cfg.with_chunk_size(n);
    }
    if let Some(n) = opt_usize(opts, "chunkOverlap")? {
        cfg = cfg.with_chunk_overlap(n);
    }
    if let Some(b) = opt_bool(opts, "summarization")? {
        cfg = cfg.with_summarization(b);
    }
    if let Some(b) = opt_bool(opts, "earlyChunkIndexing")? {
        cfg = cfg.with_early_chunk_indexing(b);
    }
    let schema = match (
        opt_value(opts, "graphSchema"),
        opt_value(opts, "graphModel"),
    ) {
        (Some(_), Some(_)) => {
            return Err(SdkError::Validation(
                "pass either `graphSchema` or its alias `graphModel`, not both".to_string(),
            ));
        }
        (Some(value), None) | (None, Some(value)) => Some(value),
        (None, None) => None,
    };
    let spec = opt_value(opts, "graphSpec");
    if spec.is_some() && schema.is_some() {
        return Err(SdkError::Validation(
            "pass either `graphSpec` or `graphSchema` (alias `graphModel`), not both".to_string(),
        ));
    }
    if let Some(value) = schema {
        let parsed = cognee::cognify::parse_graph_schema(value)
            .map_err(|e| SdkError::Validation(e.to_string()))?;
        cfg.graph_schema = parsed;
    }
    if let Some(value) = spec {
        let compiled = cognee::cognify::graph_schema_from_spec_value(value)
            .map_err(|e| SdkError::Validation(format!("invalid `graphSpec`: {e}")))?;
        cfg.graph_schema = Some(compiled);
    }
    if let Some(value) = opt_value(opts, "chunkAttachment") {
        let text = value.as_str().ok_or_else(|| {
            SdkError::Validation(format!(
                "`chunkAttachment` must be \"direct\" or \"all\", got {value}"
            ))
        })?;
        let attachment = cognee::cognify::ChunkAttachment::parse(text)
            .map_err(|e| SdkError::Validation(e.to_string()))?;
        cfg = cfg.with_chunk_attachment(attachment);
    }
    // Python's per-call `config["ontology_config"]["ontology_mode"]`: it
    // overrides `ontology.mode` for this call, and like Python an unknown
    // value warns and runs as `annotate` (`normalize_ontology_mode`).
    if let Some(value) = opt_value(opts, "ontologyMode") {
        let text = value.as_str().ok_or_else(|| {
            SdkError::Validation(format!(
                "`ontologyMode` must be \"annotate\" or \"strict\", got {value}"
            ))
        })?;
        cfg = cfg.with_ontology_mode(cognee::cognify::OntologyMode::parse_lenient(text));
    }
    Ok(cfg)
}

/// Compile a spec-DSL graph model (an object, or a string holding one) into
/// the JSON Schema `graphSchema` takes — the binding form of Python's
/// `cognee.low_level.graph_spec_to_json_schema`.
///
/// # Errors
/// [`SdkError::Validation`] for a value that is not a valid spec.
pub fn graph_spec_to_json_schema(spec: &serde_json::Value) -> Result<serde_json::Value, SdkError> {
    cognee::cognify::graph_schema_from_spec_value(spec)
        .map_err(|e| SdkError::Validation(format!("invalid graph spec: {e}")))
}

/// Log the [`unknown_cognify_opts`] of `opts` as one warning naming every
/// unknown key, so a misspelled option is visible rather than silently
/// dropped. Called once per op, from [`check_cognify_opts`].
fn warn_unknown_cognify_opts(opts: &serde_json::Value) {
    let unknown = unknown_cognify_opts(opts);
    if !unknown.is_empty() {
        tracing::warn!(
            unknown = ?unknown,
            known = ?COGNIFY_OPT_KEYS,
            "ignoring unknown cognify option(s)"
        );
    }
}

/// [`CognifyConfig::validate`](cognee::cognify::CognifyConfig::validate) as a
/// binding-boundary error.
fn validate_cognify_config(cfg: &cognee::cognify::CognifyConfig) -> Result<(), SdkError> {
    cfg.validate()
        .map_err(|e| SdkError::Validation(format!("invalid cognify options: {e}")))
}

/// Check the cognify `opts` against the cached config without building
/// anything: what [`cognify_config_with_opts`] would reject, minus building a
/// graph backend. Cheap enough to call before side effects, which is why
/// `add_and_cognify` runs it before the add.
///
/// # Errors
/// As [`apply_cognify_opts`], plus [`SdkError::Validation`] for a combination
/// [`CognifyConfig::validate`](cognee::cognify::CognifyConfig::validate)
/// rejects — including a graph schema with a non-LLM graph backend.
pub fn check_cognify_opts(svc: &CogneeServices, opts: &serde_json::Value) -> Result<(), SdkError> {
    let cfg = apply_cognify_opts(svc.cognify_config.clone(), opts)?;
    warn_unknown_cognify_opts(opts);
    if cfg.graph_schema.is_some()
        && let Some(choice) = selected_graph_backend(&svc.component_manager, opts)?
    {
        let message = if choice.from_auto {
            format!(
                "invalid cognify options: graph_schema is only supported by the LLM extractor, \
                 and no usable LLM is configured, so the `auto` extractor selected `{}`. Set \
                 LLM_API_KEY, or drop the graph schema",
                choice.kind
            )
        } else {
            "invalid cognify options: graph_schema is only supported by the LLM extractor; \
             unset graph_backend"
                .to_string()
        };
        return Err(SdkError::Validation(message));
    }
    validate_cognify_config(&cfg)
}

/// Build a per-call `CognifyConfig` by cloning the cached config and applying
/// any `opts` overrides on top (rather than mutating the cached one), then
/// validating the result.
///
/// The non-backend keys are applied by [`apply_cognify_opts`]. `"graphBackend"`
/// (else the configured `graph_extraction.backend`) is resolved through
/// [`crate::graph_backend`], which is why this is `async` and fallible:
/// building a backend can do I/O, and a kind nothing is registered under is an
/// error rather than a silent fall back to the LLM extractor. With no backend
/// registered — every build in this repository — and the default `llm`, the
/// only opts that can reach either path are ones that name a backend no build
/// here can serve, so this is inert for existing callers.
///
/// # Errors
/// As [`apply_cognify_opts`]; [`SdkError::Validation`] for a malformed or
/// unregistered `graphBackend` selection or an invalid combination (e.g.
/// `chunkAttachment` without `graphSchema`), or whatever the registered
/// factory returns.
pub async fn cognify_config_with_opts(
    svc: &CogneeServices,
    opts: &serde_json::Value,
) -> Result<cognee::cognify::CognifyConfig, SdkError> {
    let mut cfg = apply_cognify_opts(svc.cognify_config.clone(), opts)?;
    if let Some(backend) = graph_backend_from_opts(&svc.component_manager, opts).await? {
        cfg = cfg.with_graph_backend(backend);
    }
    validate_cognify_config(&cfg)?;
    Ok(cfg)
}

/// The cached [`CogneeServices::cognify_config`] with only the graph-extraction
/// backend resolved: `opts["graphBackend"]`, else the configured
/// `graph_extraction.backend`.
///
/// For the operations that cognify as a sub-step (`remember`, `improve`,
/// `update`): their opts are not cognify opts, so the chunking overrides of
/// [`cognify_config_with_opts`] do not apply, but the extractor must — the
/// configured default is a per-handle setting, and an operation that skipped
/// it would silently extract with the LLM where `cognify` would not. Call it
/// before any side effect so an unregistered kind fails before data is written
/// or deleted.
///
/// # Errors
/// As [`cognify_config_with_opts`].
pub async fn cognify_config_with_graph_backend(
    svc: &CogneeServices,
    opts: &serde_json::Value,
) -> Result<cognee::cognify::CognifyConfig, SdkError> {
    let mut cfg = svc.cognify_config.clone();
    if let Some(backend) = graph_backend_from_opts(&svc.component_manager, opts).await? {
        cfg = cfg.with_graph_backend(backend);
    }
    Ok(cfg)
}

// ---------------------------------------------------------------------------
// Result marshalling helpers.
// ---------------------------------------------------------------------------

/// Serialise the `add` outcome into the `AddResult` JSON shape.
///
/// `AddPipeline::add` returns one [`Data`] per input — **including duplicates**
/// (the duplicate branch returns the pre-existing row). We therefore cannot
/// infer dedup from an empty result the way the plan assumed. Instead the caller
/// pre-scans the dataset's existing data ids and partitions the returned items
/// into newly-added vs deduplicated by id membership (a re-added identical
/// payload dedups onto the dataset's existing row, so it keeps that row's id;
/// a new row gets a fresh `uuid4`).
///
/// Each row's `token_count` is `null` until `cognify` has counted it (see
/// [`data_records_json`]).
pub fn add_result_json(
    newly_added: &[Data],
    duplicates: &[Data],
    dataset_name: &str,
) -> Result<serde_json::Value, SdkError> {
    let added = data_records_json(newly_added)?;
    let dup = data_records_json(duplicates)?;
    Ok(json!({
        "datasetName": dataset_name,
        "added": added,
        "addedCount": newly_added.len(),
        "deduplicated": dup,
        "deduplicatedCount": duplicates.len(),
    }))
}

/// The set of data ids already attached to the named dataset, or an empty set
/// when the dataset does not exist yet. Used to distinguish newly-added items
/// from duplicates in the `add` result.
pub async fn existing_data_ids(
    svc: &CogneeServices,
    name: &str,
    owner_id: Uuid,
    tenant_id: Option<Uuid>,
) -> Result<HashSet<Uuid>, SdkError> {
    let dataset = cognee::database::IngestDb::get_dataset_by_name_in_tenant(
        &*svc.database,
        name,
        owner_id,
        tenant_id,
    )
    .await
    .map_err(|e| SdkError::Runtime(format!("failed to resolve dataset '{name}': {e}")))?;
    let Some(dataset) = dataset else {
        return Ok(HashSet::new());
    };
    let data = cognee::database::DeleteDb::get_dataset_data(&*svc.database, dataset.id)
        .await
        .map_err(|e| SdkError::Runtime(format!("failed to load data for dataset '{name}': {e}")))?;
    Ok(data.into_iter().map(|d| d.id).collect())
}

/// Partition the items returned by `add` into `(newly_added, duplicates)` using
/// the set of data ids that existed before the call.
///
/// `duplicates` holds items whose id already existed in the dataset before this
/// call; `newly_added` holds the rest.
pub fn partition_added(
    returned: Vec<Data>,
    pre_existing: &HashSet<Uuid>,
) -> (Vec<Data>, Vec<Data>) {
    returned
        .into_iter()
        .partition(|d| !pre_existing.contains(&d.id))
}

/// Resolve a dataset by name for the given owner/tenant, erroring if absent.
pub async fn resolve_dataset(
    svc: &CogneeServices,
    name: &str,
    owner_id: Uuid,
    tenant_id: Option<Uuid>,
) -> Result<Dataset, SdkError> {
    cognee::database::IngestDb::get_dataset_by_name_in_tenant(
        &*svc.database,
        name,
        owner_id,
        tenant_id,
    )
    .await
    .map_err(|e| SdkError::Runtime(format!("failed to resolve dataset '{name}': {e}")))?
    .ok_or_else(|| {
        SdkError::Validation(format!(
            "dataset '{name}' was not found for owner {owner_id}"
        ))
    })
}

/// Best-effort `User.email` lookup for cognify provenance stamping.
///
/// OSS has no `users` table, so this always returns `None`. `cognify()` then
/// uses `user_id.to_string()` as the provenance stamp. The signature is
/// preserved so call sites remain stable should a DB-backed lookup be
/// re-introduced.
pub async fn best_effort_user_email(_svc: &CogneeServices, _owner_id: Uuid) -> Option<String> {
    None
}

/// Shared cognify call: build the per-call config and invoke the 15-arg
/// `cognify(...)` free function in the exact positional order used by
/// `commands/cognify.rs`.
pub async fn run_cognify_on_items(
    svc: &CogneeServices,
    dataset: &Dataset,
    owner_id: Uuid,
    data_items: Vec<Data>,
    opts: &serde_json::Value,
) -> Result<cognee::cognify::CognifyResult, SdkError> {
    if data_items.is_empty() {
        return Ok(cognee::cognify::CognifyResult::empty());
    }

    let user_email = best_effort_user_email(svc, owner_id).await;
    // The graph extractor serves only the standard route. When every item
    // takes a code route nothing needs it, nor the LLM it may need, so it is
    // not resolved: a keyless deployment cognifies a code project (Python's
    // `needs_llm` union over the routes in play).
    // Only what this run processes counts: items an earlier run completed
    // are skipped by `cognify()` and need no extractor.
    let incremental_loading =
        apply_cognify_opts(svc.cognify_config.clone(), opts)?.incremental_loading;
    let needs_llm = cognee::cognify::rollback::pending_routes_need_llm(
        &*svc.database,
        dataset.id,
        &data_items,
        incremental_loading,
    )
    .await
    .map_err(|e| SdkError::Runtime(format!("cognify failed: {e}")))?;
    let config = if needs_llm {
        cognify_config_with_opts(svc, opts).await?
    } else {
        // Nothing is built, but a selection the caller made is still checked
        // (shape, and registered); the configured default is not.
        crate::graph_backend::check_explicit_graph_backend(&svc.component_manager, opts)?;
        let config = apply_cognify_opts(svc.cognify_config.clone(), opts)?;
        validate_cognify_config(&config)?;
        config
    };

    let result = cognee_cognify(
        data_items,
        dataset.id,
        Some(owner_id),
        user_email,
        dataset.tenant_id,
        svc.llm.clone(),
        svc.storage.clone(),
        svc.graph_db.clone(),
        svc.vector_db.clone(),
        svc.embedding_engine.clone(),
        svc.database.clone(),
        svc.pipeline_run_repo.clone(),
        svc.cpu_pool(),
        svc.ontology_resolver.clone(),
        &config,
    )
    .await
    .map_err(cognify_error)?;

    // Make the graph durable here, while nothing is in flight.
    //
    // An embedded graph (ladybug) keeps a run's nodes and edges in an
    // un-checkpointed `.wal` and only folds them into the main database file at
    // a checkpoint. Nothing in an embedded deployment reliably reaches one: the
    // `Database` destructor never runs when a phone's OS kills a backgrounded
    // process, and the auto-checkpoint fires at a moment the pipeline does not
    // choose. Until a checkpoint happens the entire graph rests on that one
    // sidecar being replayable at the next open — which is true right up until
    // it is not, and the failure is silent and total: the store reloads knowing
    // about nothing while its documents, vectors and relational rows are all
    // still there.
    //
    // The vector store already flushes after every write for exactly this
    // reason (`QdrantAdapter::flush_shard`); this is the graph's half of that
    // guarantee, and the end of a cognify is the natural quiet point for it.
    //
    // Deliberately *after* the result is in hand and deliberately not fallible:
    // see [`checkpoint_graph_after`], which every graph-mutating op shares.
    crate::ops::lifecycle::checkpoint_graph_after(svc, "cognify").await;

    Ok(result)
}

// ---------------------------------------------------------------------------
// Public top-level pipeline operations.
// ---------------------------------------------------------------------------

/// Run the add pipeline and return the `AddResult` JSON value.
///
/// `inputs_json` must be a single `{ type, … }` object or an array of them.
/// `opts` may be `serde_json::Value::Null` when no options were provided.
pub async fn add(
    state: &HandleState,
    inputs_json: serde_json::Value,
    dataset_name: &str,
    opts: &serde_json::Value,
) -> Result<serde_json::Value, SdkError> {
    let inputs = marshal_inputs(&inputs_json)?;
    let tenant_id = opts_tenant(opts)?;

    let svc = state.services().await?;
    let owner_id = state.owner_id().await?;

    // Snapshot the dataset's existing data ids before the add so we can tell
    // newly-created items from duplicates (the pipeline returns both).
    let pre_existing = existing_data_ids(&svc, dataset_name, owner_id, tenant_id).await?;

    let branch = branch_option(opts)?;
    let params = cognee::add::AddParams {
        branch,
        ..cognee::add::AddParams::default()
    };
    let returned = svc
        .add_pipeline
        .add_with_params(inputs, dataset_name, owner_id, tenant_id, &params)
        .await
        .map_err(add_error)?;

    let (newly_added, duplicates) = partition_added(returned, &pre_existing);
    add_result_json(&newly_added, &duplicates, dataset_name)
}

/// Map a failed add onto the binding error: a dataset whose re-embed has not
/// finished is the caller's, as Python's `DatasetReembedIncompleteError` is a
/// `CogneeValidationError` ([`crate::ops::retrieval::reembed_incomplete_error`]);
/// anything else is a runtime failure.
fn add_error(error: Box<dyn std::error::Error>) -> SdkError {
    match error.downcast_ref::<cognee::add::IngestionError>() {
        Some(cognee::add::IngestionError::DatasetReembedIncomplete(refusal)) => {
            crate::ops::retrieval::reembed_incomplete_error(refusal)
        }
        _ => SdkError::Runtime(format!("add failed: {error}")),
    }
}

/// Map a failed cognify onto the binding error: a collection of another
/// vector length is the caller's, as Python's
/// `CollectionVectorLengthMismatchError` is a `CogneeValidationError` (see
/// [`crate::ops::retrieval::collection_length_mismatch_error`]), and so is a
/// dataset whose re-embed has not finished
/// ([`crate::ops::retrieval::reembed_incomplete_in`]); anything else is a
/// runtime failure.
fn cognify_error(error: cognee::cognify::CognifyError) -> SdkError {
    match error.collection_length_mismatch() {
        Some(mismatch) => crate::ops::retrieval::collection_length_mismatch_error(mismatch),
        None => crate::ops::retrieval::reembed_incomplete_in(&error)
            .unwrap_or_else(|| SdkError::Runtime(format!("cognify failed: {error}"))),
    }
}

/// Resolve the dataset by name, load its items, and run cognify.
///
/// `opts` may be `serde_json::Value::Null` when no options were provided.
pub async fn cognify(
    state: &HandleState,
    dataset_name: &str,
    opts: &serde_json::Value,
) -> Result<serde_json::Value, SdkError> {
    let tenant_id = opts_tenant(opts)?;

    let svc = state.services().await?;
    // Up front, so invalid options fail even on a dataset with nothing to
    // cognify (which returns before the per-call config is built).
    check_cognify_opts(&svc, opts)?;
    let owner_id = state.owner_id().await?;

    let dataset = resolve_dataset(&svc, dataset_name, owner_id, tenant_id).await?;

    let data_items = cognee::database::DeleteDb::get_dataset_data(&*svc.database, dataset.id)
        .await
        .map_err(|e| {
            SdkError::Runtime(format!(
                "failed to load data for dataset '{dataset_name}': {e}"
            ))
        })?;

    let result = run_cognify_on_items(&svc, &dataset, owner_id, data_items, opts).await?;
    Ok(cognify_result_json(&result))
}

/// Sequential add → cognify on the freshly-added items, plus any duplicate
/// that is not cognified (no `pipeline_status`): a pinned row the add
/// refreshed with new content, such as a re-added code repository whose
/// code changed, has its cognify marker cleared and is cognified again.
///
/// If there is nothing to cognify, cognify is skipped entirely and a zeroed
/// `CogneeCognifyResult` is returned. `opts` may be `serde_json::Value::Null`
/// when no options were provided.
pub async fn add_and_cognify(
    state: &HandleState,
    inputs_json: serde_json::Value,
    dataset_name: &str,
    opts: &serde_json::Value,
) -> Result<serde_json::Value, SdkError> {
    let inputs = marshal_inputs(&inputs_json)?;
    let tenant_id = opts_tenant(opts)?;
    // Before the add, not after: a caller who named a backend this build cannot
    // serve should not have their documents ingested by a call that was always
    // going to fail at the cognify half. The keyless `auto` default is left to
    // the cognify half, which needs it only for a document to extract, while
    // an input may be code.
    check_graph_backend_before_add(&state.cm, opts, &inputs)?;

    let svc = state.services().await?;
    // Likewise for every other cognify option: a misspelled chunk attachment
    // or a schema that does not compile must fail before anything is written.
    check_cognify_opts(&svc, opts)?;
    let owner_id = state.owner_id().await?;

    let pre_existing = existing_data_ids(&svc, dataset_name, owner_id, tenant_id).await?;

    let returned = svc
        .add_pipeline
        .add(inputs, dataset_name, owner_id, tenant_id)
        .await
        .map_err(add_error)?;

    let (newly_added, duplicates) = partition_added(returned, &pre_existing);
    let to_cognify: Vec<Data> = newly_added
        .iter()
        .chain(
            duplicates
                .iter()
                .filter(|row| row.pipeline_status.is_none()),
        )
        .cloned()
        .collect();

    if to_cognify.is_empty() {
        // Everything was a cognified duplicate: skip cognify, return a zeroed
        // summary.
        return Ok(json!({
            "add": add_result_json(&newly_added, &duplicates, dataset_name)?,
            "cognify": cognify_result_json(&cognee::cognify::CognifyResult::empty()),
        }));
    }

    // Resolve the dataset for its id/tenant, but cognify the just-added items
    // directly (do not re-load the whole dataset).
    let dataset = resolve_dataset(&svc, dataset_name, owner_id, tenant_id).await?;
    let result = run_cognify_on_items(&svc, &dataset, owner_id, to_cognify, opts).await?;

    // Cognify has now counted the added items' tokens, so report the stored
    // rows rather than the pre-cognify snapshot, whose `token_count` is still
    // the uncomputed sentinel (SDK-951).
    let newly_added = refresh_rows(&svc, newly_added).await;

    Ok(json!({
        "add": add_result_json(&newly_added, &duplicates, dataset_name)?,
        "cognify": cognify_result_json(&result),
    }))
}

/// Re-read each of `rows` by id, keeping their order. A row that cannot be
/// re-read is returned as it was passed in.
///
/// `add_and_cognify` uses it to report the `token_count` cognify stored rather
/// than the pre-cognify snapshot `add` returned (SDK-951). Best-effort: the
/// cognify it follows has already succeeded, so a failed read is logged and
/// that row is returned unchanged (its count then reads `null`) rather than
/// failing the call. Reads only the given rows, never the whole dataset.
pub async fn refresh_rows(svc: &CogneeServices, rows: Vec<Data>) -> Vec<Data> {
    let mut refreshed = Vec::with_capacity(rows.len());
    for row in rows {
        match cognee::database::IngestDb::get_data(&*svc.database, row.id).await {
            Ok(Some(stored)) => refreshed.push(stored),
            Ok(None) => refreshed.push(row),
            Err(e) => {
                tracing::warn!(
                    data_id = %row.id,
                    error = %e,
                    "could not re-read an added row after cognify; reporting it as added"
                );
                refreshed.push(row);
            }
        }
    }
    refreshed
}

/// The `branch` option: the branch to clone for each GitHub/GitLab repository
/// URL (Python `add(branch=...)`, which `remember()` forwards), checked before
/// anything is stored.
pub(crate) fn branch_option(opts: &serde_json::Value) -> Result<Option<String>, SdkError> {
    match opts.get("branch") {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(serde_json::Value::String(branch)) => {
            cognee::add::resolve_repo::check_branch_name(branch)
                .map_err(|e| SdkError::Validation(e.to_string()))?;
            Ok(Some(branch.clone()))
        }
        Some(_) => Err(SdkError::Validation(
            "`branch` must be a string".to_string(),
        )),
    }
}

#[cfg(test)]
mod add_error_tests {
    use super::*;

    /// An add refused for a dataset whose re-embed has not finished is a
    /// validation error worded as Python's `str()` of
    /// `DatasetReembedIncompleteError`; any other add failure is a runtime one.
    #[test]
    fn an_unfinished_reembed_is_a_validation_error() {
        let refusal = cognee::api::DatasetReembedIncomplete {
            dataset_id: uuid::Uuid::from_u128(7),
            target_model: "next-model".to_string(),
        };
        let error: Box<dyn std::error::Error> = Box::new(
            cognee::add::IngestionError::DatasetReembedIncomplete(refusal.clone()),
        );
        match add_error(error) {
            SdkError::Validation(message) => assert_eq!(message, refusal.python_str()),
            other => panic!("expected Validation, got {other:?}"),
        }
        let other: Box<dyn std::error::Error> = "disk full".into();
        match add_error(other) {
            SdkError::Runtime(message) => assert_eq!(message, "add failed: disk full"),
            other => panic!("expected Runtime, got {other:?}"),
        }
    }
}
