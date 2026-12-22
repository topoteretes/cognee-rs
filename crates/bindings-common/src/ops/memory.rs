//! Shared async memory operations: `remember`, `remember_entry`, `improve`.
//!
//! These functions contain the pure-Rust async logic that is shared between
//! every language binding surface (C API, Neon JS, Python). Each function takes
//! a [`HandleState`] reference and `serde_json::Value` arguments, performs the
//! operation against the underlying cognee APIs, and returns a
//! `serde_json::Value` result (or an [`SdkError`]).
//!
//! The binding-specific wrappers (C string parsing, Neon JS promise settling,
//! Python `future_into_py`, etc.) live in the individual binding crates and
//! call through to these shared functions.
//!
//! ## Input wire shapes (opts / entry keys are camelCase)
//!
//! The argument objects below use camelCase keys. Result shapes differ by op:
//! `improve` is hand-built as camelCase (see [`improve_result_json`]),
//! but `remember` / `remember_entry` pass the `RememberResult` struct straight
//! through `serde_json::to_value`, so their result keys are **snake_case** —
//! deliberately, to preserve Python-SDK wire parity (Python's
//! `RememberResult.to_dict()` emits snake_case; the HTTP v2 remember DTO makes
//! the same carve-out). See issue #46.
//!
//! ### `remember` opts
//! ```json
//! {"sessionId":"...", "selfImprovement":bool, "tenant":"<uuid>",
//!  "extractor":"auto"|"llm"|"gliner", "graphBackend":...,
//!  "contentType":"code", "nodeSet":[...], "raiseOnError":bool,
//!  "repoCredentials":"<token>", "indexVectors":bool}
//! ```
//!
//! `{"contentType":"code", "nodeSet":[...], "raiseOnError":bool}` indexes
//! repositories as a code graph, keyless (Python
//! `remember(content_type="code")`): local paths (`{type:"file", path}` or a
//! path string) and remote git URLs, shallow-cloned under
//! `code_graph.clones_dir` (refused when `allow_http_requests`
//! disables them). One item per repository,
//! `{kind:"code_repository", source, path, id, pipeline_run_id}`; `source`
//! never carries URL credentials. `repoCredentials` is a token for private
//! https remotes, handed to git through its environment only (an empty one
//! is none). `indexVectors: true` also embeds the code graph's nodes through
//! the configured embedding engine (Python `index_vectors`; off by default,
//! so the default run makes no embedding call). `nodeSet` tags every code
//! node (one `NodeSet` node per name), as in Python. `sessionId` and `branch` are refused with it, as is `indexVectors`
//! or `repoCredentials` without it. `branch` without `contentType` is
//! forwarded to the `add` step, as Python does: the branch to clone for each
//! GitHub/GitLab repository URL among the inputs. It is refused with
//! `sessionId`, which never adds.
//!
//! `extractor` (Python's argument) and `graphBackend` select the graph
//! extractor as for `cognify`; `extractor` with `sessionId` is an error, as in
//! Python, since a session-scoped remember does not cognify.
//!
//! ### `remember_entry` entry (discriminated union on `"type"`)
//! ```json
//! {"type":"qa", "question":"...", "answer":"...", "context":"...",
//!  "feedbackText":"...", "feedbackScore":N, "usedGraphElementIds":{...}}
//! {"type":"trace", "originFunction":"...", "status":"...",
//!  "methodParams":..., "methodReturnValue":...,
//!  "memoryQuery":"...", "memoryContext":"...", "errorMessage":"...",
//!  "generateFeedbackWithLlm":bool}
//! {"type":"feedback", "qaId":"...", "feedbackText":"...", "feedbackScore":N}
//! ```
//!
//! ### `improve` opts (required: `datasetName`)
//! ```json
//! {"datasetName":"...", "datasetId":"<uuid>", "sessionIds":["..."],
//!  "feedbackAlpha":0.1, "tenant":"<uuid>", "buildGlobalContextIndex":bool,
//!  "reviewConflicts":bool, "buildTruthSubspace":bool, "runInBackground":bool}
//! ```
//!
//! `buildGlobalContextIndex` / `reviewConflicts` follow
//! `improve.global_context_index` / `improve.review_conflicts` when absent
//! (an explicit value wins either way); only `buildTruthSubspace` is an opt-in
//! (default `false`). With `runInBackground: true` the dataset is resolved
//! (a name resolves or is created; an unknown or unwritable `datasetId` is a
//! validation error) and the options are validated first, as Python does,
//! then the op returns a `running` result (`background: true`,
//! `finished: false`, no stages, the resolved `datasetId`/`datasetName`) and
//! the run continues as a process-wide background task
//! ([`cognee::api::improve::improve_in_background`]). Callers wait for it with
//! the `waitForBackgroundTasks` op, which every binding exposes; `close()`
//! waits too. There is no per-run handle.
//!
//! `datasetId` (optional) targets a dataset the caller already resolved and
//! authorized, possibly one shared with it, as Python's
//! `improve(dataset=<UUID>)`; without it `datasetName` is looked up among the
//! caller's own datasets.
//!
//! ### `improve` result
//! ```json
//! {"datasetId":"<uuid>"|null, "datasetName":"...", "sessionIds":["..."],
//!  "stages":[{"stage":"feedback_weights", "status":"completed"|"already_completed"|
//!             "skipped"|"errored", "reason":...|null, "error":...|null,
//!             "counts":{"sessions":1}, "durationMs":N, "run":{...}|null}, ...],
//!  "background":false, "finished":true, "error":null,
//!  "status":"completed"|"errored"|"skipped"|"running"}
//! ```
//!
//! `stages` holds one entry per improve stage, in registry order. A fatal
//! `persist_session_qa` failure is an error, not a result.
//!
//! A stage's `run` is the memify run a pipeline-backed stage reports (Python's
//! `StageResult.run`, a `PipelineRunCompleted`): the HTTP `/improve` shape of
//! [`cognee::api::StageRunInfo`] with its keys in camelCase,
//! `{"status":"PipelineRunCompleted", "pipelineRunId":"<uuid>",
//! "datasetId":"<uuid>", "datasetName":"...", "payload":null,
//! "dataIngestionInfo":[{"runInfo":{...the same run, "dataIngestionInfo":null},
//! "dataId":null}], "dataIds":[]}`. `feedback_weights`, `persist_session_qa`,
//! `persist_agent_traces` and `global_context_index` set it when they complete
//! on an existing dataset; `pipelineRunId` names the stage's `memify_pipeline`
//! rows in `pipeline_runs`. Every other stage and outcome has `"run": null`.

use std::sync::Arc;

use serde_json::json;

use cognee::api::{
    ImproveParams, ImproveResult, RememberCodeParams, RememberContentType, RememberOptionCheck,
    StageRunInfo, remember_code, remember_entry, remember_with_params, validate_remember_options,
};
use cognee::models::{FeedbackEntry, MemoryEntry, QAEntry, TraceEntry};

use crate::wire::marshal_inputs;
use crate::{CogneeServices, HandleState, SdkError};

// ---------------------------------------------------------------------------
// opts helpers.
// ---------------------------------------------------------------------------

/// Parse an optional `tenant` UUID string out of an `opts` object.
///
/// Re-exported from `ops::pipeline` rather than copied: three identical copies
/// of this parser existed, all silently treating a present non-string `tenant`
/// as absent, and a fix to one would not have reached the others.
use super::pipeline::opts_tenant;

// ---------------------------------------------------------------------------
// MemoryEntry marshalling.
// ---------------------------------------------------------------------------

/// Marshal a `{ "type": "qa"|"trace"|"feedback", … }` JSON object into a
/// [`MemoryEntry`]. Returns [`SdkError::Validation`] for unknown types or
/// missing required fields.
pub fn marshal_memory_entry(value: &serde_json::Value) -> Result<MemoryEntry, SdkError> {
    let obj = value
        .as_object()
        .ok_or_else(|| SdkError::Validation("memory entry must be an object".to_string()))?;
    let ty = obj.get("type").and_then(|v| v.as_str()).ok_or_else(|| {
        SdkError::Validation("memory entry is missing a string `type`".to_string())
    })?;

    match ty {
        "qa" => {
            let question = obj
                .get("question")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let answer = obj
                .get("answer")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let context = obj
                .get("context")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let feedback_text = obj
                .get("feedbackText")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            let feedback_score = obj
                .get("feedbackScore")
                .and_then(|v| v.as_i64())
                .map(|n| n as i32);
            let used_graph_element_ids = obj.get("usedGraphElementIds").cloned();
            Ok(MemoryEntry::Qa(QAEntry {
                question,
                answer,
                context,
                feedback_text,
                feedback_score,
                used_graph_element_ids,
            }))
        }
        "trace" => {
            let origin_function = obj
                .get("originFunction")
                .and_then(|v| v.as_str())
                .ok_or_else(|| {
                    SdkError::Validation("trace entry requires `originFunction`".to_string())
                })?
                .to_string();
            let status = obj
                .get("status")
                .and_then(|v| v.as_str())
                .unwrap_or("success")
                .to_string();
            let method_params = obj.get("methodParams").cloned();
            let method_return_value = obj.get("methodReturnValue").cloned();
            let memory_query = obj
                .get("memoryQuery")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let memory_context = obj
                .get("memoryContext")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let error_message = obj
                .get("errorMessage")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let generate_feedback_with_llm = obj
                .get("generateFeedbackWithLlm")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            Ok(MemoryEntry::Trace(TraceEntry {
                origin_function,
                status,
                method_params,
                method_return_value,
                memory_query,
                memory_context,
                error_message,
                generate_feedback_with_llm,
            }))
        }
        "feedback" => {
            let qa_id = obj
                .get("qaId")
                .and_then(|v| v.as_str())
                .ok_or_else(|| SdkError::Validation("feedback entry requires `qaId`".to_string()))?
                .to_string();
            let feedback_text = obj
                .get("feedbackText")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            let feedback_score = obj
                .get("feedbackScore")
                .and_then(|v| v.as_i64())
                .map(|n| n as i32);
            Ok(MemoryEntry::Feedback(FeedbackEntry {
                qa_id,
                feedback_text,
                feedback_score,
            }))
        }
        other => Err(SdkError::Validation(format!(
            "unknown memory entry type `{other}`. Valid: qa, trace, feedback"
        ))),
    }
}

// ---------------------------------------------------------------------------
// Public top-level memory operations.
// ---------------------------------------------------------------------------

/// Run the `remember` pipeline: ingest inputs, cognify, optionally improve.
///
/// `inputs_json` must be a single `{ type, … }` object or an array of them.
/// `opts` may be `serde_json::Value::Null` when no options were provided.
pub async fn run_remember(
    state: &HandleState,
    inputs_json: serde_json::Value,
    dataset_name: &str,
    opts: &serde_json::Value,
) -> Result<serde_json::Value, SdkError> {
    let inputs = marshal_inputs(&inputs_json)?;
    let tenant_id = opts_tenant(opts)?;
    let session_id_owned = opts
        .get("sessionId")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let session_id: Option<&str> = session_id_owned.as_deref();

    // `contentType` and the options that depend on it, checked in Python's
    // order before anything is stored.
    let content_type = validate_remember_options(RememberOptionCheck {
        content_type: opt_str(opts, "contentType")?,
        session_id,
        branch: opt_str(opts, "branch")?,
        repo_credentials: opts.get("repoCredentials").is_some_and(|v| !v.is_null()),
        index_vectors: opt_bool(opts, "indexVectors")?,
    })
    .map_err(remember_error)?;
    if content_type == Some(RememberContentType::Code) {
        return run_remember_code(state, inputs, dataset_name, tenant_id, opts).await;
    }
    // Python forwards `branch` to `add()` (SDK-1704): checked before anything
    // is stored, and refused with `sessionId` (above), which never adds.
    let add_params = cognee::add::AddParams {
        branch: super::pipeline::branch_option(opts)?,
        ..cognee::add::AddParams::default()
    };
    if session_id.is_some()
        && opts
            .get(crate::graph_backend::EXTRACTOR_OPT)
            .is_some_and(|v| !v.is_null())
    {
        return Err(SdkError::Validation(
            "`extractor` is not supported when `sessionId` is provided".to_string(),
        ));
    }
    // Python's `remember(self_improvement=True)` improves unless told not to.
    let self_improvement = opts
        .get("selfImprovement")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);

    let svc = state.services().await?;
    let owner_id = state.owner_id().await?;

    // Resolved before `remember` writes anything: an unregistered extractor
    // kind fails here instead of after ingestion. A session-scoped remember
    // does not cognify, so it resolves none (with no LLM key, `auto` would
    // otherwise fail it over a GLiNER extractor it never uses).
    let cognify_config = Arc::new(if session_id.is_some() {
        svc.cognify_config.clone()
    } else {
        super::pipeline::cognify_config_with_graph_backend(svc.as_ref(), opts).await?
    });

    let (improve_config, personalization, auto_feedback) = {
        let settings = state.cm.settings();
        (
            settings.auto_improve_config(),
            settings.preference_config(),
            settings.auto_feedback_enabled(),
        )
    };
    let result = remember_with_params(
        inputs,
        dataset_name,
        session_id,
        self_improvement,
        owner_id,
        tenant_id,
        svc.add_pipeline.clone(),
        svc.llm.clone(),
        svc.storage.clone(),
        svc.graph_db.clone(),
        svc.vector_db.clone(),
        svc.embedding_engine.clone(),
        Some(svc.database.clone()),
        Some(svc.session_store.clone()),
        Some(svc.session_manager.clone()),
        svc.ontology_resolver.clone(),
        cognify_config,
        improve_config,
        personalization,
        auto_feedback,
        &add_params,
    )
    .await
    .map_err(remember_error)?;

    crate::ops::lifecycle::checkpoint_graph_after(svc.as_ref(), "remember").await;

    serde_json::to_value(&result)
        .map_err(|e| SdkError::Runtime(format!("failed to serialize RememberResult: {e}")))
}

/// A refused argument is a validation error carrying Python's message as is,
/// a collection of another vector length one worded as Python's `str()` of
/// it ([`crate::ops::retrieval::collection_length_mismatch_error`]), and so
/// is a dataset whose re-embed has not finished
/// ([`crate::ops::retrieval::reembed_incomplete_in`]); anything else failed
/// the remember.
fn remember_error(error: cognee::api::ApiError) -> SdkError {
    match error {
        cognee::api::ApiError::InvalidArgument(message) => SdkError::Validation(message),
        cognee::api::ApiError::CollectionVectorLengthMismatch(mismatch) => {
            crate::ops::retrieval::collection_length_mismatch_error(&mismatch)
        }
        other => crate::ops::retrieval::reembed_incomplete_in(&other)
            .unwrap_or_else(|| SdkError::Runtime(format!("remember failed: {other}"))),
    }
}

/// An optional string option; present but not a string is a validation error.
fn opt_str<'a>(opts: &'a serde_json::Value, key: &str) -> Result<Option<&'a str>, SdkError> {
    match opts.get(key) {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(serde_json::Value::String(s)) => Ok(Some(s.as_str())),
        Some(_) => Err(SdkError::Validation(format!("`{key}` must be a string"))),
    }
}

/// An optional boolean option; present but not a boolean is a validation error.
fn opt_bool(opts: &serde_json::Value, key: &str) -> Result<Option<bool>, SdkError> {
    match opts.get(key) {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(serde_json::Value::Bool(b)) => Ok(Some(*b)),
        Some(_) => Err(SdkError::Validation(format!("`{key}` must be a boolean"))),
    }
}

/// `remember` with `contentType: "code"`: index local repositories as a code
/// graph ([`remember_code`]). Keyless: no LLM or graph extractor is resolved.
/// `nodeSet` tags every code node, as in Python; `raiseOnError` (default
/// `true`, Python's default) set to `false` records a failed repository on
/// its item instead of failing the call. `indexVectors: true` also embeds the
/// code nodes through the handle's embedding engine (the default makes no
/// embedding call).
async fn run_remember_code(
    state: &HandleState,
    inputs: Vec<cognee::models::DataInput>,
    dataset_name: &str,
    tenant_id: Option<uuid::Uuid>,
    opts: &serde_json::Value,
) -> Result<serde_json::Value, SdkError> {
    let raise_on_error = opt_bool(opts, "raiseOnError")?.unwrap_or(true);
    let index_vectors = opt_bool(opts, "indexVectors")?.unwrap_or(false);
    let svc = state.services().await?;
    // Nothing is extracted, but a graph extractor selection the caller made
    // is still checked (shape, and registered), as for a keyless cognify of
    // code items; the configured default is not.
    crate::graph_backend::check_explicit_graph_backend(&svc.component_manager, opts)?;
    let owner_id = state.owner_id().await?;
    // Read before the call: the settings guard must not live across its await.
    let skip_connection_test = svc.component_manager.settings().skip_connection_test;
    let result = remember_code(RememberCodeParams {
        data: inputs,
        dataset_name: dataset_name.to_string(),
        owner_id,
        tenant_id,
        dataset_id: None,
        // Read as `add` reads it (`ops::data`): the array's strings.
        node_set: opts
            .get("nodeSet")
            .and_then(serde_json::Value::as_array)
            .map(|names| {
                names
                    .iter()
                    .filter_map(|name| name.as_str().map(str::to_owned))
                    .collect()
            }),
        repo_credentials: opt_str(opts, "repoCredentials")?.map(str::to_string),
        index_vectors,
        embedding_engine: index_vectors.then(|| svc.embedding_engine.clone()),
        skip_connection_test,
        raise_on_error,
        add_pipeline: svc.add_pipeline.clone(),
        storage: svc.storage.clone(),
        graph_db: svc.graph_db.clone(),
        vector_db: svc.vector_db.clone(),
        db: svc.database.clone(),
        cognify_config: Arc::new(svc.cognify_config.clone()),
    })
    .await
    .map_err(remember_error)?;

    crate::ops::lifecycle::checkpoint_graph_after(svc.as_ref(), "remember").await;

    serde_json::to_value(&result)
        .map_err(|e| SdkError::Runtime(format!("failed to serialize RememberResult: {e}")))
}

/// Store a single typed memory entry (QA, trace, or feedback).
///
/// `entry_json` is a discriminated-union object; `opts` may be
/// `serde_json::Value::Null` when no options were provided. `opts.datasetId`
/// (optional UUID string) targets a dataset by id; the session is bound to
/// the resolved dataset (see [`remember_entry`]).
pub async fn run_remember_entry(
    state: &HandleState,
    entry_json: serde_json::Value,
    dataset_name: &str,
    session_id: &str,
    opts: &serde_json::Value,
) -> Result<serde_json::Value, SdkError> {
    let tenant_id = opts_tenant(opts)?;
    let dataset_id = dataset_id_opt(opts)?;
    let entry = marshal_memory_entry(&entry_json)?;

    let svc = state.services().await?;
    let owner_id = state.owner_id().await?;

    let result = remember_entry(
        entry,
        dataset_name,
        dataset_id,
        session_id,
        owner_id,
        tenant_id,
        Some(svc.database.clone()),
        svc.add_pipeline.acl_db().cloned(),
        svc.add_pipeline.dataset_locks().cloned(),
        Some(svc.session_store.clone()),
        Some(svc.session_manager.clone()),
        Some(svc.llm.clone()),
    )
    .await
    .map_err(|e| {
        write_refusal_error(e, |other| {
            SdkError::Runtime(format!("remember_entry failed: {other}"))
        })
    })?;

    serde_json::to_value(&result)
        .map_err(|e| SdkError::Runtime(format!("failed to serialize RememberResult: {e}")))
}

/// Apply graph improvement based on session feedback.
///
/// `opts` must contain `"datasetName"` (required); all other fields are
/// optional. `opts` may not be `serde_json::Value::Null` — callers must
/// validate that `datasetName` is present before or rely on the
/// [`SdkError::Validation`] returned here.
pub async fn run_improve(
    state: &HandleState,
    opts: &serde_json::Value,
) -> Result<serde_json::Value, SdkError> {
    let dataset_name = opts
        .get("datasetName")
        .and_then(|v| v.as_str())
        .ok_or_else(|| SdkError::Validation("`datasetName` is required for improve".to_string()))?
        .to_string();

    let session_ids: Option<Vec<String>> = opts.get("sessionIds").and_then(|v| {
        v.as_array().map(|arr| {
            arr.iter()
                .filter_map(|x| x.as_str().map(|s| s.to_string()))
                .collect()
        })
    });

    // Optional id of a dataset the caller already resolved and authorized
    // (possibly owned by another user); Python `improve(dataset=<UUID>)`. A
    // present but non-string id is rejected rather than ignored: ignoring it
    // would silently fall back to the by-name lookup among the caller's own
    // datasets.
    let dataset_id = dataset_id_opt(opts)?;

    // Explicit wins; otherwise `improve()` uses `improve.feedback_alpha`.
    let feedback_alpha = opts.get("feedbackAlpha").and_then(|v| v.as_f64());
    let (improve_config, personalization, auto_feedback) = {
        let settings = state.cm.settings();
        let config = settings
            .improve_config()
            .map_err(|e| SdkError::Validation(e.to_string()))?;
        (
            config,
            settings.preference_config(),
            settings.auto_feedback_enabled(),
        )
    };

    let tenant_id = opts_tenant(opts)?;
    let flags = improve_flags(opts)?;

    let svc = state.services().await?;
    let owner_id = state.owner_id().await?;
    let cognify_config =
        super::pipeline::cognify_config_with_graph_backend(svc.as_ref(), opts).await?;

    let session_ids = session_ids.map(|ids| ids.into_iter().filter(|s| !s.is_empty()).collect());
    let run = ImproveRun {
        dataset_name,
        dataset_id,
        session_ids,
        owner_id,
        tenant_id,
        feedback_alpha,
        config: improve_config,
        personalization,
        auto_feedback,
        flags,
    };

    if flags.run_in_background {
        // As Python's `improve(run_in_background=True)`: the library resolves
        // and authorizes the dataset and validates the options before it
        // spawns, so those errors reach the caller. The returned result is
        // `running`; callers wait with `waitForBackgroundTasks` (or
        // `close()`, which waits). The graph checkpoint runs after the run,
        // inside the same background task.
        let checkpoint_svc = Arc::clone(&svc);
        let running = cognee::api::improve::improve_in_background_then(
            run.owned_params(svc.as_ref(), cognify_config),
            move |_outcome| async move {
                crate::ops::lifecycle::checkpoint_graph_after(checkpoint_svc.as_ref(), "improve")
                    .await;
            },
        )
        .await
        .map_err(|e| write_refusal_error(e, improve_error))?;
        return Ok(improve_result_json(&running));
    }

    let result = cognee::api::improve(run.params(svc.as_ref(), &cognify_config))
        .await
        .map_err(improve_error)?;

    crate::ops::lifecycle::checkpoint_graph_after(svc.as_ref(), "improve").await;

    Ok(improve_result_json(&result))
}

/// The resolved inputs of one `improve` run, owned so a background task can
/// hold them.
struct ImproveRun {
    dataset_name: String,
    dataset_id: Option<uuid::Uuid>,
    session_ids: Option<Vec<String>>,
    owner_id: uuid::Uuid,
    tenant_id: Option<uuid::Uuid>,
    feedback_alpha: Option<f64>,
    config: cognee::api::improve::ImproveConfig,
    personalization: cognee::search::PreferenceConfig,
    auto_feedback: bool,
    flags: ImproveFlags,
}

impl ImproveRun {
    /// The owned library params of a background run, engines from `svc`.
    fn owned_params(
        self,
        svc: &CogneeServices,
        cognify_config: cognee::cognify::CognifyConfig,
    ) -> cognee::api::improve::OwnedImproveParams {
        cognee::api::improve::OwnedImproveParams {
            dataset_name: self.dataset_name,
            dataset_id: self.dataset_id,
            session_ids: self.session_ids,
            owner_id: self.owner_id,
            tenant_id: self.tenant_id,
            feedback_alpha: self.feedback_alpha,
            config: self.config,
            personalization: self.personalization,
            auto_feedback: self.auto_feedback,
            build_global_context_index: self.flags.build_global_context_index,
            review_conflicts: self.flags.review_conflicts,
            build_truth_subspace: self.flags.build_truth_subspace,
            llm: svc.llm.clone(),
            storage: svc.storage.clone(),
            graph_db: svc.graph_db.clone(),
            vector_db: svc.vector_db.clone(),
            embedding_engine: svc.embedding_engine.clone(),
            ontology_resolver: svc.ontology_resolver.clone(),
            db: Some(svc.database.clone()),
            session_store: Some(svc.session_store.clone()),
            session_manager: Some(svc.session_manager.clone()),
            add_pipeline: Some(Arc::clone(&svc.add_pipeline)),
            // The add pipeline's registry and ACL (none here), else the
            // process-wide registry and ownership.
            dataset_locks: None,
            acl_db: None,
            cognify_config,
        }
    }

    /// The library params of a synchronous run: the two build flags come
    /// from the opts, the engines from `svc`.
    fn params<'a>(
        self,
        svc: &'a CogneeServices,
        cognify_config: &'a cognee::cognify::CognifyConfig,
    ) -> ImproveParams<'a> {
        ImproveParams {
            dataset_name: self.dataset_name,
            dataset_id: self.dataset_id,
            session_ids: self.session_ids,
            owner_id: self.owner_id,
            tenant_id: self.tenant_id,
            feedback_alpha: self.feedback_alpha,
            config: self.config,
            personalization: self.personalization,
            auto_feedback: self.auto_feedback,
            build_global_context_index: self.flags.build_global_context_index,
            review_conflicts: self.flags.review_conflicts,
            build_truth_subspace: self.flags.build_truth_subspace,
            run_in_background: false,
            llm: svc.llm.clone(),
            storage: svc.storage.clone(),
            graph_db: svc.graph_db.clone(),
            vector_db: svc.vector_db.clone(),
            embedding_engine: svc.embedding_engine.clone(),
            ontology_resolver: svc.ontology_resolver.clone(),
            db: Some(svc.database.clone()),
            session_store: Some(svc.session_store.clone()),
            session_manager: Some(svc.session_manager.clone()),
            add_pipeline: Some(svc.add_pipeline.as_ref()),
            // The add pipeline's registry (none here), else the process-wide one.
            dataset_locks: None,
            cognify_config,
        }
    }
}

/// The boolean `improve` opts that are not part of the dataset selection.
/// The two `Option` flags follow their settings when absent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct ImproveFlags {
    run_in_background: bool,
    build_global_context_index: Option<bool>,
    review_conflicts: Option<bool>,
    build_truth_subspace: bool,
}

/// Parse `runInBackground` and `buildTruthSubspace` (default `false`), and
/// `buildGlobalContextIndex` / `reviewConflicts` (absent or null follows the
/// `improve.*` setting; an explicit value wins either way). A present
/// non-boolean is rejected.
fn improve_flags(opts: &serde_json::Value) -> Result<ImproveFlags, SdkError> {
    let flag = |key: &str| super::pipeline::opt_bool(opts, key).map(Option::unwrap_or_default);
    Ok(ImproveFlags {
        run_in_background: flag("runInBackground")?,
        build_global_context_index: super::pipeline::opt_bool(opts, "buildGlobalContextIndex")?,
        review_conflicts: super::pipeline::opt_bool(opts, "reviewConflicts")?,
        build_truth_subspace: flag("buildTruthSubspace")?,
    })
}

/// The `datasetId` opt of `improve` and `remember_entry`: `None` when absent
/// or null, else a UUID string.
fn dataset_id_opt(opts: &serde_json::Value) -> Result<Option<uuid::Uuid>, SdkError> {
    match opts.get("datasetId") {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(serde_json::Value::String(raw)) => uuid::Uuid::parse_str(raw)
            .map(Some)
            .map_err(|e| SdkError::Validation(format!("`datasetId` is not a valid UUID: {e}"))),
        Some(other) => Err(SdkError::Validation(format!(
            "`datasetId` must be a UUID string, got {other}"
        ))),
    }
}

/// The binding error of a write into one dataset the caller names (a
/// background `improve` refused before dispatch, a `remember_entry`): a bad
/// option or a session bound to another dataset
/// ([`ApiError::InvalidArgument`](cognee::api::ApiError::InvalidArgument)),
/// and an unknown dataset id or a dataset the caller may not write
/// ([`ApiError::PermissionDenied`](cognee::api::ApiError::PermissionDenied)),
/// are the caller's to fix: a validation error carrying the message as is.
/// Anything else goes through `otherwise`.
fn write_refusal_error(
    error: cognee::api::ApiError,
    otherwise: impl FnOnce(cognee::api::ApiError) -> SdkError,
) -> SdkError {
    match error {
        cognee::api::ApiError::InvalidArgument(message)
        | cognee::api::ApiError::PermissionDenied(message) => SdkError::Validation(message),
        other => otherwise(other),
    }
}

/// The binding error of a failed `improve()`. A fatal-stage abort keeps its
/// partial result ([`SdkError::ImproveAborted`]), as Python's raised error
/// carries `improve_result`; anything else is a runtime error.
fn improve_error(error: cognee::api::ApiError) -> SdkError {
    match error {
        cognee::api::ApiError::ImproveAborted { result, .. } => SdkError::ImproveAborted {
            message: result
                .error
                .clone()
                .unwrap_or_else(|| "a fatal improve stage errored".to_string()),
            improve_result: Box::new(improve_result_json(&result)),
        },
        other => SdkError::Runtime(format!("improve failed: {other}")),
    }
}

/// Serialise an [`ImproveResult`] to the binding wire shape: Python's
/// `ImproveResult` with camelCase keys, one entry per stage in registry order
/// (each with its `run`, see [`stage_run_json`]) and the computed `status`.
pub fn improve_result_json(result: &ImproveResult) -> serde_json::Value {
    let stages: Vec<serde_json::Value> = result
        .stages
        .iter()
        .map(|stage| {
            json!({
                "stage": stage.stage,
                "status": stage.status.as_str(),
                "reason": stage.reason,
                "error": stage.error,
                "counts": stage.counts,
                "durationMs": stage.duration_ms,
                "run": stage.run.as_ref().map(stage_run_json),
            })
        })
        .collect();

    json!({
        "datasetId": result.dataset_id.map(|id| id.to_string()),
        "datasetName": result.dataset_name,
        "sessionIds": result.session_ids,
        "stages": stages,
        "background": result.background,
        "finished": result.finished,
        "error": result.error,
        "status": result.status().as_str(),
    })
}

/// A stage's `run` in the binding wire shape: what HTTP `/improve` returns
/// for it ([`StageRunInfo`]'s `Serialize`, Python's serialized
/// `PipelineRunCompleted`) with every key in camelCase, nested ones included
/// (`pipelineRunId`, `dataIngestionInfo[].runInfo`, `dataId`, `dataIds`).
/// Python SDK callers read the same fields as the snake_case attributes of
/// `StageResult.run`; the values are unchanged.
pub fn stage_run_json(run: &StageRunInfo) -> serde_json::Value {
    let run_info = |data_ingestion_info: serde_json::Value| {
        json!({
            "status": "PipelineRunCompleted",
            "pipelineRunId": run.pipeline_run_id,
            "datasetId": run.dataset_id,
            "datasetName": run.dataset_name,
            "payload": null,
            "dataIngestionInfo": data_ingestion_info,
        })
    };
    // The nested run info carries no per-item list, so, as in Python, it has
    // no `dataIds`; the outer one lists none (memify runs over no `Data` row).
    let mut wire = run_info(json!([{
        "runInfo": run_info(serde_json::Value::Null),
        "dataId": null,
    }]));
    if let Some(fields) = wire.as_object_mut() {
        fields.insert("dataIds".to_string(), json!([]));
    }
    wire
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "test code")]
mod tests {
    use super::*;
    use cognee::api::StageResult;

    /// A remember that failed on a collection of another vector length is a
    /// validation error worded as Python's `str()` of it, as from search and
    /// recall.
    #[test]
    fn a_collection_length_mismatch_is_a_validation_error() {
        let mismatch = cognee::cognee_vector::CollectionVectorLengthMismatch {
            collection: "Entity_name".to_string(),
            stored: 3,
            configured: 8,
        };
        let expected = format!(
            "CollectionVectorLengthMismatchError: {mismatch} (Status code: 409) Fix: {}",
            mismatch.remediation()
        );
        match remember_error(cognee::api::ApiError::CollectionVectorLengthMismatch(
            mismatch,
        )) {
            SdkError::Validation(message) => assert_eq!(message, expected),
            other => panic!("expected Validation, got {other:?}"),
        }
    }

    #[test]
    fn improve_flags_default_unset_and_reach_each_field() {
        assert_eq!(improve_flags(&json!({})).unwrap(), ImproveFlags::default());
        assert_eq!(
            improve_flags(&json!({"runInBackground": null})).unwrap(),
            ImproveFlags::default()
        );
        let flags = improve_flags(&json!({
            "runInBackground": true,
            "buildGlobalContextIndex": true,
            "reviewConflicts": false,
            "buildTruthSubspace": true,
        }))
        .unwrap();
        assert!(flags.run_in_background);
        assert_eq!(flags.build_global_context_index, Some(true));
        assert_eq!(flags.review_conflicts, Some(false));
        assert!(flags.build_truth_subspace);
        let only_truth = improve_flags(&json!({"buildTruthSubspace": true})).unwrap();
        assert!(only_truth.build_truth_subspace);
        // Absent follows the setting; an explicit `false` overrides it.
        assert_eq!(only_truth.build_global_context_index, None);
        assert_eq!(only_truth.review_conflicts, None);
        let off = improve_flags(&json!({"buildGlobalContextIndex": false})).unwrap();
        assert_eq!(off.build_global_context_index, Some(false));
    }

    #[test]
    fn improve_flags_reject_non_booleans() {
        for key in [
            "runInBackground",
            "buildGlobalContextIndex",
            "reviewConflicts",
            "buildTruthSubspace",
        ] {
            for bad in [json!("true"), json!(1)] {
                let err = improve_flags(&json!({ key: bad })).unwrap_err();
                assert!(matches!(err, SdkError::Validation(_)), "{err:?}");
                assert!(err.to_string().contains(key), "{err}");
            }
        }
    }

    // Python attaches `improve_result` to the error a fatal-stage abort
    // raises; the binding error keeps it in the wire shape.
    #[test]
    fn an_aborted_improve_keeps_its_partial_result() {
        let mut result = ImproveResult::new("docs", vec!["s1".to_string()]);
        result
            .stages
            .push(StageResult::errored("persist_session_qa", "boom"));
        result.error = Some("boom".to_string());
        let error = improve_error(cognee::api::ApiError::ImproveAborted {
            result: Box::new(result.clone()),
            budget_exhausted: false,
        });
        assert_eq!(error.code(), "IMPROVE_ABORTED");
        assert_eq!(error.to_string(), "improve failed: boom");
        assert_eq!(error.improve_result(), Some(&improve_result_json(&result)));
        assert!(
            error
                .detailed_message()
                .starts_with("improve failed: boom\nimprove_result: {")
        );

        let other = improve_error(cognee::api::ApiError::Improve("lookup".to_string()));
        assert_eq!(other.code(), "RUNTIME_ERROR");
        assert!(other.improve_result().is_none());
    }

    #[test]
    fn improve_result_json_is_camel_case_with_the_computed_status() {
        let mut result = ImproveResult::new("docs", vec!["s1".to_string()]);
        result
            .stages
            .push(StageResult::skipped("review_conflicts", "turned_off"));
        let wire = improve_result_json(&result);
        assert_eq!(
            wire,
            json!({
                "datasetId": null,
                "datasetName": "docs",
                "sessionIds": ["s1"],
                "stages": [{"stage": "review_conflicts", "status": "skipped",
                            "reason": "turned_off", "error": null, "counts": {},
                            "durationMs": 0, "run": null}],
                "background": false,
                "finished": true,
                "error": null,
                "status": "skipped",
            })
        );
    }

    // Python's `StageResult.run` on a completed memify stage: the HTTP shape
    // of the run, every key camelCase; `null` on every other stage.
    #[test]
    fn improve_result_json_carries_each_stage_run_in_camel_case() {
        let run = StageRunInfo {
            pipeline_run_id: uuid::Uuid::from_u128(1),
            dataset_id: uuid::Uuid::from_u128(2),
            dataset_name: "docs".to_string(),
        };
        let mut result = ImproveResult::new("docs", vec![]);
        result.dataset_id = Some(run.dataset_id);
        result.stages = vec![
            StageResult::skipped("feedback_weights", "no_session_ids"),
            StageResult::completed("global_context_index")
                .with_run(Some(run.clone()))
                .with_counts([("nodes_written", 0)]),
        ];
        let wire = improve_result_json(&result);
        let run_id = "00000000-0000-0000-0000-000000000001";
        let dataset_id = "00000000-0000-0000-0000-000000000002";
        assert_eq!(wire["stages"][0]["run"], serde_json::Value::Null);
        assert_eq!(
            wire["stages"][1]["run"],
            json!({
                "status": "PipelineRunCompleted",
                "pipelineRunId": run_id,
                "datasetId": dataset_id,
                "datasetName": "docs",
                "payload": null,
                "dataIngestionInfo": [{
                    "runInfo": {
                        "status": "PipelineRunCompleted",
                        "pipelineRunId": run_id,
                        "datasetId": dataset_id,
                        "datasetName": "docs",
                        "payload": null,
                        "dataIngestionInfo": null,
                    },
                    "dataId": null,
                }],
                "dataIds": [],
            })
        );
        // The same run as HTTP `/improve` serialises it, only re-keyed.
        let http = serde_json::to_value(&result.stages[1]).unwrap();
        assert_eq!(
            camel_case_keys(http["run"].clone()),
            wire["stages"][1]["run"]
        );
    }

    /// Re-key every object in `value` from snake_case to camelCase.
    fn camel_case_keys(value: serde_json::Value) -> serde_json::Value {
        match value {
            serde_json::Value::Object(fields) => fields
                .into_iter()
                .map(|(key, value)| (snake_to_camel(&key), camel_case_keys(value)))
                .collect::<serde_json::Map<_, _>>()
                .into(),
            serde_json::Value::Array(items) => items.into_iter().map(camel_case_keys).collect(),
            other => other,
        }
    }

    fn snake_to_camel(key: &str) -> String {
        let mut parts = key.split('_');
        let mut out = parts.next().unwrap_or_default().to_string();
        for part in parts {
            let mut chars = part.chars();
            if let Some(first) = chars.next() {
                out.extend(first.to_uppercase());
                out.push_str(chars.as_str());
            }
        }
        out
    }

    // Python `improve(dataset=<UUID>)`: the id is taken as given; a value that
    // is not a UUID string is an error, never a silent fall back to the name.
    #[test]
    fn dataset_id_opt_parses_a_uuid_string() {
        let id = uuid::Uuid::new_v4();
        assert_eq!(dataset_id_opt(&json!({})).unwrap(), None);
        assert_eq!(dataset_id_opt(&json!({"datasetId": null})).unwrap(), None);
        assert_eq!(
            dataset_id_opt(&json!({"datasetId": id.to_string()})).unwrap(),
            Some(id)
        );
        for bad in [json!({"datasetId": "nope"}), json!({"datasetId": 7})] {
            assert!(matches!(dataset_id_opt(&bad), Err(SdkError::Validation(_))));
        }
    }

    // A refused write (bad argument, binding mismatch, a dataset the caller
    // may not write) is the caller's to fix; any other failure is not.
    #[test]
    fn write_refusal_error_maps_refusals_to_validation() {
        use cognee::api::ApiError;
        let runtime = |e: ApiError| SdkError::Runtime(format!("remember_entry failed: {e}"));
        let refusals: [fn(String) -> ApiError; 2] =
            [ApiError::InvalidArgument, ApiError::PermissionDenied];
        for refusal in refusals {
            let message = "session bound to another dataset".to_string();
            match write_refusal_error(refusal(message.clone()), runtime) {
                SdkError::Validation(got) => assert_eq!(got, message),
                other => panic!("expected a validation error, got {other:?}"),
            }
        }
        assert!(matches!(
            write_refusal_error(ApiError::Ingestion("db down".to_string()), runtime),
            SdkError::Runtime(m) if m.contains("remember_entry failed") && m.contains("db down")
        ));
    }
}
