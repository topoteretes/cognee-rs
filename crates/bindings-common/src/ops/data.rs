//! Shared async data-management operations: `forget`, `update`, `prune_data`,
//! `prune_system`.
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
//! ## Wire shapes
//!
//! ### `forget` target (camelCase keys required)
//!
//! ```json
//! {"kind":"item","dataId":"<uuid>","dataset":{"name":"…"}|{"id":"<uuid>"}}
//! {"kind":"dataset","dataset":{"name":"…"}|{"id":"<uuid>"}}
//! {"kind":"all"}
//! ```
//!
//! ### `prune_system` opts (camelCase keys required, all optional)
//!
//! ```json
//! {"pruneGraph":bool,"pruneVector":bool,"pruneMetadata":bool,"pruneCache":bool}
//! ```
//!
//! ### Result shapes (all camelCase)
//!
//! `forget`:       `{"target":"…","deleteResult":{…}}`
//! `update`:       `{"dataId":"…","deleteResult":{…},"cognifyResult":{…}}`
//! `prune_data`:   `null`
//! `prune_system`: `{"dataPruned":bool,"graphPruned":bool,"vectorPruned":bool,
//!                   "metadataPruned":bool,"cachePruned":bool}`

use serde_json::json;
use uuid::Uuid;

use cognee::add::generate_dataset_id;
use cognee::api::{
    DatasetRef, ForgetTarget, PruneTarget, forget as cognee_forget,
    prune_data as cognee_prune_data, prune_system_with_storage as cognee_prune_system_with_storage,
    update as cognee_update,
};
use cognee::database::IngestDb;

use crate::wire::{cognify_result_json, marshal_inputs};
use crate::{HandleState, SdkError};

// ---------------------------------------------------------------------------
// opts helpers
// ---------------------------------------------------------------------------

/// Parse an optional `tenant` UUID string out of an `opts` object.
///
/// Re-exported from `ops::pipeline` rather than copied: three identical copies
/// of this parser existed, all silently treating a present non-string `tenant`
/// as absent, and a fix to one would not have reached the others.
use super::pipeline::opts_tenant;

// ---------------------------------------------------------------------------
// ForgetTarget marshalling (shared by all binding surfaces).
// ---------------------------------------------------------------------------

/// Marshal a discriminated-union JSON value into a [`ForgetTarget`].
///
/// The `kind` field selects the variant; wire keys must already be camelCase
/// (`"dataId"`, not `"data_id"`).
pub fn marshal_forget_target(value: &serde_json::Value) -> Result<ForgetTarget, SdkError> {
    let obj = value
        .as_object()
        .ok_or_else(|| SdkError::Validation("forget target must be an object".to_string()))?;
    let kind = obj.get("kind").and_then(|v| v.as_str()).ok_or_else(|| {
        SdkError::Validation("forget target is missing a string `kind`".to_string())
    })?;

    match kind {
        "item" => {
            let data_id_str = obj.get("dataId").and_then(|v| v.as_str()).ok_or_else(|| {
                SdkError::Validation("item target requires a `dataId` UUID string".to_string())
            })?;
            let data_id = Uuid::parse_str(data_id_str)
                .map_err(|e| SdkError::Validation(format!("invalid `dataId` UUID: {e}")))?;
            let dataset = marshal_dataset_ref(obj.get("dataset"))?;
            Ok(ForgetTarget::Item { data_id, dataset })
        }
        "dataset" => {
            let dataset = marshal_dataset_ref(obj.get("dataset"))?;
            Ok(ForgetTarget::Dataset { dataset })
        }
        "all" => Ok(ForgetTarget::All),
        other => Err(SdkError::Validation(format!(
            "unknown forget target kind `{other}`. Valid: item, dataset, all"
        ))),
    }
}

/// Marshal `{"name":"…"}` or `{"id":"…"}` into a [`DatasetRef`].
pub fn marshal_dataset_ref(value: Option<&serde_json::Value>) -> Result<DatasetRef, SdkError> {
    let obj = value
        .and_then(|v| v.as_object())
        .ok_or_else(|| SdkError::Validation("dataset reference must be an object".to_string()))?;

    if let Some(name) = obj.get("name").and_then(|v| v.as_str()) {
        return Ok(DatasetRef::Name(name.to_string()));
    }
    if let Some(id_str) = obj.get("id").and_then(|v| v.as_str()) {
        let id = Uuid::parse_str(id_str)
            .map_err(|e| SdkError::Validation(format!("invalid dataset `id` UUID: {e}")))?;
        return Ok(DatasetRef::Id(id));
    }
    Err(SdkError::Validation(
        "dataset reference must have either `name` or `id`".to_string(),
    ))
}

// ---------------------------------------------------------------------------
// Public top-level data operations.
// ---------------------------------------------------------------------------

/// Delete data from the knowledge graph.
///
/// `target_json` is a discriminated union on `"kind"` (camelCase keys).
/// `opts` may be `serde_json::Value::Null` when no options were provided.
///
/// Optional `opts` fields (camelCase):
/// - `"tenant"`: tenant UUID string the call acts in, as for every other op.
///   Dataset references resolve, and `all` deletes, only within that tenant
///   (strict: no tenant means the tenant-less datasets only).
///
/// Returns `{"target":"…","deleteResult":{…}}`.
pub async fn forget(
    state: &HandleState,
    target_json: serde_json::Value,
    opts: &serde_json::Value,
) -> Result<serde_json::Value, SdkError> {
    // Python's `forget` acts in the calling user's tenant (topoteretes/cognee@351fc3274
    // cognee/api/v1/forget/forget.py:36-61); a binding names that tenant in
    // `opts.tenant`, as add/cognify/update/search do. Parsed before anything
    // runs, so a malformed tenant is refused rather than ignored.
    let tenant_id = opts_tenant(opts)?;
    let target = marshal_forget_target(&target_json)?;

    let svc = state.services().await?;
    let owner_id = state.owner_id().await?;

    let db_ref: &dyn IngestDb = svc.database.as_ref();

    // Dataset references resolve among the owner's datasets in `tenant_id`
    // only (strict, Python D4).
    let result = cognee_forget(
        target,
        owner_id,
        tenant_id,
        svc.delete_service.as_ref(),
        Some(db_ref),
    )
    .await
    .map_err(|e| SdkError::Runtime(format!("forget failed: {e}")))?;

    let delete_result_json = serde_json::to_value(&result.delete_result)
        .map_err(|e| SdkError::Runtime(format!("failed to serialize DeleteResult: {e}")))?;

    crate::ops::lifecycle::checkpoint_graph_after(svc.as_ref(), "forget").await;

    Ok(json!({
        "target": result.target,
        "deleteResult": delete_result_json,
    }))
}

/// Replace a data item with new content and re-cognify.
///
/// `data_id_str` is a UUID string. `new_data_json` is a `{ type, … }` object
/// or array. `opts` may be `serde_json::Value::Null`.
///
/// Optional `opts` fields (camelCase):
/// - `"datasetId"`: explicit dataset UUID string (falls back to name-derived ID)
/// - `"tenant"`: tenant UUID string
/// - `"nodeSet"`: JSON array of node identifier strings
/// - `"preferredLoaders"`: JSON object mapping MIME type / extension → loader name
/// - `"incrementalLoading"`: bool (default `true`, as Python's `update()`:
///   the re-cognify skips the dataset's other, already-cognified items)
///
/// Returns `{"dataId":"…","deleteResult":{…},"cognifyResult":{…}}`; `dataId`
/// is the document's id, unchanged by the update (a pre-fork id resolves to the
/// row it forked into).
pub async fn update(
    state: &HandleState,
    data_id_str: &str,
    new_data_json: serde_json::Value,
    dataset_name: &str,
    opts: &serde_json::Value,
) -> Result<serde_json::Value, SdkError> {
    let data_id = Uuid::parse_str(data_id_str)
        .map_err(|e| SdkError::Validation(format!("invalid `dataId` UUID: {e}")))?;
    let tenant_id = opts_tenant(opts)?;
    let new_data = marshal_inputs(&new_data_json)?;

    let svc = state.services().await?;
    let owner_id = state.owner_id().await?;

    // Resolve `dataset_id`: prefer an explicit UUID from opts; fall back to
    // the deterministic name-derived ID used by all other bindings.
    let dataset_id = opts
        .get("datasetId")
        .and_then(|v| v.as_str())
        .map(|s| {
            Uuid::parse_str(s)
                .map_err(|e| SdkError::Validation(format!("invalid `datasetId` UUID: {e}")))
        })
        .transpose()?
        .unwrap_or_else(|| generate_dataset_id(dataset_name, owner_id, tenant_id));

    // Parse optional extra params from opts.
    let node_set: Option<Vec<String>> = opts.get("nodeSet").and_then(|v| v.as_array()).map(|arr| {
        arr.iter()
            .filter_map(|s| s.as_str().map(str::to_owned))
            .collect()
    });
    let preferred_loaders: Option<Vec<(String, String)>> = opts
        .get("preferredLoaders")
        .and_then(|v| v.as_object())
        // `serde_json` keeps the object's key order (`preserve_order`), which
        // is the order the loaders are tried in.
        .map(|obj| {
            obj.iter()
                .map(|(k, v)| (k.clone(), v.as_str().unwrap_or_default().to_owned()))
                .collect()
        });
    let incremental_loading = update_incremental_loading(opts);

    // Resolved before `update` drops the item's memory: an unregistered
    // extractor kind fails here, with nothing touched.
    let cognify_config =
        super::pipeline::cognify_config_with_graph_backend(svc.as_ref(), opts).await?;

    let result = cognee_update(
        data_id,
        new_data,
        dataset_id,
        dataset_name,
        owner_id,
        tenant_id,
        node_set,
        preferred_loaders,
        incremental_loading,
        // No ACL backend: `update` then admits only the caller's own dataset
        // in `tenant_id`, so a foreign `datasetId` is `PermissionDenied`.
        None,
        svc.delete_service.as_ref(),
        svc.add_pipeline.as_ref(),
        svc.llm.clone(),
        svc.storage.clone(),
        svc.graph_db.clone(),
        svc.vector_db.clone(),
        svc.embedding_engine.clone(),
        Some(svc.database.clone()),
        svc.ontology_resolver.clone(),
        &cognify_config,
    )
    .await
    .map_err(update_error)?;

    let delete_result_json = serde_json::to_value(&result.delete_result)
        .map_err(|e| SdkError::Runtime(format!("failed to serialize delete_result: {e}")))?;
    let cognify_result_val = result
        .cognify_result
        .as_ref()
        .map(cognify_result_json)
        .unwrap_or(serde_json::Value::Null);

    crate::ops::lifecycle::checkpoint_graph_after(svc.as_ref(), "update").await;

    Ok(json!({
        "dataId": result.data_id.to_string(),
        "deleteResult": delete_result_json,
        "cognifyResult": cognify_result_val,
    }))
}

/// An update whose cognify failed on a collection of another vector length
/// is a validation error worded as Python's `str()` of it
/// ([`crate::ops::retrieval::collection_length_mismatch_error`]), one on a
/// dataset whose re-embed has not finished likewise
/// ([`crate::ops::retrieval::reembed_incomplete_in`]); anything else failed
/// the update.
fn update_error(error: cognee::api::ApiError) -> SdkError {
    match error {
        cognee::api::ApiError::CollectionVectorLengthMismatch(mismatch) => {
            crate::ops::retrieval::collection_length_mismatch_error(&mismatch)
        }
        other => crate::ops::retrieval::reembed_incomplete_in(&other)
            .unwrap_or_else(|| SdkError::Runtime(format!("update failed: {other}"))),
    }
}

/// Remove all files from data storage.
///
/// Returns `serde_json::Value::Null` on success (void op, wire shape "null").
pub async fn prune_data(state: &HandleState) -> Result<serde_json::Value, SdkError> {
    let svc = state.services().await?;
    cognee_prune_data(svc.storage.as_ref())
        .await
        .map_err(|e| SdkError::Runtime(format!("prune_data failed: {e}")))?;
    // Void op — callers that expose this as a Python None or JS undefined
    // should check for Null and convert accordingly.
    Ok(serde_json::Value::Null)
}

/// Selective backend cleanup (graph, vector, session cache, optional metadata).
///
/// `opts` may be `serde_json::Value::Null`; all fields default to Python's
/// `PruneTarget::default_system()` values when absent.
///
/// Returns `{"dataPruned":bool,"graphPruned":bool,"vectorPruned":bool,
///            "metadataPruned":bool,"cachePruned":bool}`.
pub async fn prune_system(
    state: &HandleState,
    opts: &serde_json::Value,
) -> Result<serde_json::Value, SdkError> {
    let defaults = PruneTarget::default_system();
    let target = PruneTarget {
        graph: opts
            .get("pruneGraph")
            .and_then(|v| v.as_bool())
            .unwrap_or(defaults.graph),
        vector: opts
            .get("pruneVector")
            .and_then(|v| v.as_bool())
            .unwrap_or(defaults.vector),
        metadata: opts
            .get("pruneMetadata")
            .and_then(|v| v.as_bool())
            .unwrap_or(defaults.metadata),
        cache: opts
            .get("pruneCache")
            .and_then(|v| v.as_bool())
            .unwrap_or(defaults.cache),
    };

    // An lbug 0.12-0.14 Ladybug store is refused before opening (unless the
    // override is on), so the engines below could not be built to wipe it.
    // The graph is discarded anyway: remove such a store first, if nothing in
    // this process or another has it open (SDK-1694 O12). Only for a call
    // that is otherwise valid, so an invalid one deletes nothing: the handle
    // passes the cheap checks first. Only the shared store: under per-dataset
    // storage (`ENABLE_BACKEND_ACCESS_CONTROL`) the prune drops each
    // dataset's own stores and never touches the shared `<system root>/graph`,
    // so neither does this (per-dataset 0.14 stores are out of scope; the
    // library still refuses a graph-only prune there).
    #[cfg(feature = "ladybug")]
    if target.graph {
        state.preflight()?;
        if !state.cm.settings().enable_access_control {
            state
                .cm
                .remove_legacy_graph_store()
                .map_err(|e| SdkError::Runtime(format!("prune_system failed: {e}")))?;
        }
    }

    let svc = state.services().await?;

    let dataset_storage = svc
        .component_manager
        .dataset_storage()
        .await
        .map_err(|e| SdkError::Runtime(format!("prune_system failed: {e}")))?;
    let result = cognee_prune_system_with_storage(
        &target,
        Some(svc.graph_db.as_ref()),
        Some(svc.vector_db.as_ref()),
        Some(svc.session_store.as_ref()),
        dataset_storage
            .as_deref()
            .map(|s| s as &dyn cognee::database::DatasetStorageLifecycle),
    )
    .await
    .map_err(|e| SdkError::Runtime(format!("prune_system failed: {e}")))?;

    if result.graph_pruned {
        crate::ops::lifecycle::checkpoint_graph_after(svc.as_ref(), "prune_system").await;
    }

    Ok(json!({
        "dataPruned": result.data_pruned,
        "graphPruned": result.graph_pruned,
        "vectorPruned": result.vector_pruned,
        "metadataPruned": result.metadata_pruned,
        "cachePruned": result.cache_pruned,
    }))
}

/// `update`'s `incrementalLoading` option. Python's `update()` defaults it to
/// `True` (`cognee/api/v1/update/update.py:42`): the re-cognify processes the
/// replaced document and skips the dataset's other, already-cognified items.
fn update_incremental_loading(opts: &serde_json::Value) -> bool {
    opts.get("incrementalLoading")
        .and_then(|v| v.as_bool())
        .unwrap_or(true)
}

#[cfg(test)]
mod update_opts_tests {
    use super::update_incremental_loading;

    #[test]
    fn incremental_loading_defaults_to_true_as_in_python() {
        assert!(update_incremental_loading(&serde_json::Value::Null));
        assert!(update_incremental_loading(&serde_json::json!({})));
        assert!(!update_incremental_loading(
            &serde_json::json!({"incrementalLoading": false})
        ));
        assert!(update_incremental_loading(
            &serde_json::json!({"incrementalLoading": true})
        ));
    }
}

#[cfg(test)]
mod update_error_tests {
    use super::*;

    /// An update whose cognify failed on a collection of another vector
    /// length is a validation error worded as Python's `str()` of it, as from
    /// search, recall and remember; anything else stays a runtime error.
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
        match update_error(cognee::api::ApiError::CollectionVectorLengthMismatch(
            mismatch,
        )) {
            SdkError::Validation(message) => assert_eq!(message, expected),
            other => panic!("expected Validation, got {other:?}"),
        }
        let other = cognee::api::ApiError::InvalidArgument("bad".to_string());
        let expected = format!("update failed: {other}");
        match update_error(other) {
            SdkError::Runtime(message) => assert_eq!(message, expected),
            other => panic!("expected Runtime, got {other:?}"),
        }
    }
}
