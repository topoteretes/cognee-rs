//! Shared async dataset-management operations: `list_datasets`, `list_data`,
//! `has_data`, `dataset_status`, `empty_dataset`, `delete_data`,
//! `delete_all_datasets`, `reembed_dataset`.
//!
//! These functions contain the pure-Rust async logic shared between every
//! language binding surface (C API, Neon JS, Python). Each function takes a
//! [`HandleState`] reference plus typed arguments, performs the operation
//! against `DatasetManager` from `cognee`, and returns a
//! `serde_json::Value` result (or an [`SdkError`]).
//!
//! The binding-specific wrappers (C string parsing, Neon JS promise settling,
//! Python `future_into_py`, etc.) live in the individual binding crates and
//! call through to these shared functions.
//!
//! ## Serde notes
//! - `Dataset`, `Data`, `DeleteResult` ARE `Serialize` → direct serde.
//! - `PipelineRunStatus` IS `Serialize` but `HashMap<Uuid, PipelineRunStatus>`
//!   has non-string JSON keys → convert to `HashMap<String, _>` before
//!   serialising.
//! - `has_data` returns `serde_json::Value::Bool(b)` (strict JSON bool).
//!
//! ## Tenant
//! Every op passes [`HandleState::tenant_id`] (`None` for the default user):
//! a tenant-less caller lists, reads and deletes only tenant-less datasets
//! (strict equality, Python `get_all_user_permission_datasets.py:49-53@37f788bd2`),
//! so datasets written with a per-call `tenant` opt are not listed here.

use std::collections::HashMap;
use std::sync::Arc;

use uuid::Uuid;

use cognee::api::{DatasetDb, DatasetManager, ReembedError};
use cognee::delete::DeleteMode;

use crate::{HandleState, SdkError};

/// List all datasets for the current owner.
///
/// Returns a JSON array of `Dataset` objects.
pub async fn list_datasets(state: &HandleState) -> Result<serde_json::Value, SdkError> {
    let svc = state.services().await?;
    let owner_id = state.owner_id().await?;

    let mgr = DatasetManager::new(Arc::clone(&svc.database) as Arc<dyn DatasetDb>);
    let datasets = mgr
        .list_datasets(owner_id, state.tenant_id())
        .await
        .map_err(|e| SdkError::Runtime(format!("list_datasets failed: {e}")))?;

    serde_json::to_value(&datasets)
        .map_err(|e| SdkError::Runtime(format!("failed to serialize datasets: {e}")))
}

/// List all data items in a dataset.
///
/// `dataset_id_str` is a UUID string. Returns a JSON array of `Data` objects
/// whose `token_count` is `null` until cognify has counted the item.
pub async fn list_data(
    state: &HandleState,
    dataset_id_str: &str,
) -> Result<serde_json::Value, SdkError> {
    let dataset_id = Uuid::parse_str(dataset_id_str)
        .map_err(|e| SdkError::Validation(format!("invalid dataset id UUID: {e}")))?;
    let svc = state.services().await?;
    let owner_id = state.owner_id().await?;

    let mgr = DatasetManager::new(Arc::clone(&svc.database) as Arc<dyn DatasetDb>);
    let items = mgr
        .list_data(dataset_id, owner_id, state.tenant_id())
        .await
        .map_err(|e| SdkError::Runtime(format!("list_data failed: {e}")))?;

    // `token_count` is `null` until cognify has counted the item (SDK-951).
    crate::wire::data_records_json(&items)
}

/// Check whether a dataset has any data.
///
/// `dataset_id_str` is a UUID string. Returns a JSON bool (`true` / `false`).
/// The read is authorized like Python's `datasets.has_data`
/// (`cognee/api/v1/datasets/datasets.py:160-166@37f788bd2`), which never
/// answers `false` for a dataset it cannot read: a non-UUID string is a
/// validation error (as for `list_data`), and a UUID that is not one of the
/// handle user's datasets in its tenant (unknown, foreign or other-tenant) is
/// a runtime error.
pub async fn has_data(
    state: &HandleState,
    dataset_id_str: &str,
) -> Result<serde_json::Value, SdkError> {
    let dataset_id = Uuid::parse_str(dataset_id_str)
        .map_err(|e| SdkError::Validation(format!("invalid dataset id UUID: {e}")))?;
    let svc = state.services().await?;
    let owner_id = state.owner_id().await?;

    let mgr = DatasetManager::new(Arc::clone(&svc.database) as Arc<dyn DatasetDb>);
    let has = mgr
        .has_data(dataset_id, owner_id, state.tenant_id())
        .await
        .map_err(|e| SdkError::Runtime(format!("has_data failed: {e}")))?;

    Ok(serde_json::Value::Bool(has))
}

/// Get the pipeline run status for a list of dataset UUIDs.
///
/// `ids_json` is a `serde_json::Value::Array` of UUID strings.
/// Returns a JSON object: `{"<uuid>": "<status-string>", …}`.
pub async fn dataset_status(
    state: &HandleState,
    ids_json: serde_json::Value,
) -> Result<serde_json::Value, SdkError> {
    let ids: Vec<Uuid> = ids_json
        .as_array()
        .ok_or_else(|| SdkError::Validation("datasetIds must be a JSON array".to_string()))?
        .iter()
        .map(|v| {
            v.as_str()
                .and_then(|s| Uuid::parse_str(s).ok())
                .ok_or_else(|| {
                    SdkError::Validation("each datasetId must be a valid UUID string".to_string())
                })
        })
        .collect::<Result<Vec<_>, _>>()?;

    let svc = state.services().await?;

    let mgr = DatasetManager::new(Arc::clone(&svc.database) as Arc<dyn DatasetDb>);
    let statuses = mgr
        .get_status(&ids)
        .await
        .map_err(|e| SdkError::Runtime(format!("get_status failed: {e}")))?;

    // Convert HashMap<Uuid, HashMap<String, PipelineRunStatus>> →
    // HashMap<String, HashMap<String, _>> so outer JSON keys are valid strings.
    let string_keyed: HashMap<String, _> = statuses
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect();

    serde_json::to_value(&string_keyed)
        .map_err(|e| SdkError::Runtime(format!("failed to serialize status map: {e}")))
}

/// Remove all data items from a dataset and delete the dataset record.
///
/// `dataset_id_str` is a UUID string. Returns a `DeleteResult` JSON object.
pub async fn empty_dataset(
    state: &HandleState,
    dataset_id_str: &str,
) -> Result<serde_json::Value, SdkError> {
    let dataset_id = Uuid::parse_str(dataset_id_str)
        .map_err(|e| SdkError::Validation(format!("invalid dataset id UUID: {e}")))?;
    let svc = state.services().await?;
    let owner_id = state.owner_id().await?;

    let mgr = DatasetManager::new(Arc::clone(&svc.database) as Arc<dyn DatasetDb>);
    let result = mgr
        .empty_dataset(
            dataset_id,
            owner_id,
            state.tenant_id(),
            svc.delete_service.as_ref(),
        )
        .await
        .map_err(|e| SdkError::Runtime(format!("empty_dataset failed: {e}")))?;

    crate::ops::lifecycle::checkpoint_graph_after(svc.as_ref(), "empty_dataset").await;

    serde_json::to_value(&result)
        .map_err(|e| SdkError::Runtime(format!("failed to serialize DeleteResult: {e}")))
}

/// The [`DeleteMode`] a binding `delete_data` call runs, from its `opts`.
///
/// Soft unless `"softDelete"` is explicitly `false`: Python's
/// `datasets.delete_data` always deletes soft, so an absent (or non-boolean)
/// `softDelete` runs Soft too (SDK-1566). `"softDelete": false` is an explicit
/// hard request and runs [`DeleteMode::Hard`], with its degree-one sweep.
fn delete_mode(opts: &serde_json::Value) -> DeleteMode {
    match opts.get("softDelete").and_then(|v| v.as_bool()) {
        Some(false) => DeleteMode::Hard,
        Some(true) | None => DeleteMode::Soft,
    }
}

/// Delete a specific data item from a dataset.
///
/// `dataset_id_str` and `data_id_str` are UUID strings. `opts` is a JSON object
/// with optional boolean fields (camelCase keys):
/// - `"softDelete"` (default `true`; see [`delete_mode`])
/// - `"deleteDatasetIfEmpty"` (default `false`)
///
/// Returns a `DeleteResult` JSON object.
pub async fn delete_data(
    state: &HandleState,
    dataset_id_str: &str,
    data_id_str: &str,
    opts: &serde_json::Value,
) -> Result<serde_json::Value, SdkError> {
    let dataset_id = Uuid::parse_str(dataset_id_str)
        .map_err(|e| SdkError::Validation(format!("invalid dataset id UUID: {e}")))?;
    let data_id = Uuid::parse_str(data_id_str)
        .map_err(|e| SdkError::Validation(format!("invalid data id UUID: {e}")))?;
    let delete_dataset_if_empty = opts
        .get("deleteDatasetIfEmpty")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let mode = delete_mode(opts);

    let svc = state.services().await?;
    let owner_id = state.owner_id().await?;

    let mgr = DatasetManager::new(Arc::clone(&svc.database) as Arc<dyn DatasetDb>);
    let result = mgr
        .delete_data(
            dataset_id,
            data_id,
            owner_id,
            state.tenant_id(),
            mode,
            delete_dataset_if_empty,
            svc.delete_service.as_ref(),
        )
        .await
        .map_err(|e| SdkError::Runtime(format!("delete_data failed: {e}")))?;

    crate::ops::lifecycle::checkpoint_graph_after(svc.as_ref(), "delete_data").await;

    serde_json::to_value(&result)
        .map_err(|e| SdkError::Runtime(format!("failed to serialize DeleteResult: {e}")))
}

/// Delete all datasets for the current owner.
///
/// Returns a JSON array of `DeleteResult` objects.
pub async fn delete_all_datasets(state: &HandleState) -> Result<serde_json::Value, SdkError> {
    let svc = state.services().await?;
    let owner_id = state.owner_id().await?;

    let mgr = DatasetManager::new(Arc::clone(&svc.database) as Arc<dyn DatasetDb>);
    let results = mgr
        .delete_all(owner_id, state.tenant_id(), svc.delete_service.as_ref())
        .await
        .map_err(|e| SdkError::Runtime(format!("delete_all failed: {e}")))?;

    crate::ops::lifecycle::checkpoint_graph_after(svc.as_ref(), "delete_all_datasets").await;

    serde_json::to_value(&results)
        .map_err(|e| SdkError::Runtime(format!("failed to serialize DeleteResult[]: {e}")))
}

/// Compute a dataset's vectors again with the configured embedding model
/// ([`cognee::api::reembed_dataset`], Python's `reembed_dataset`).
///
/// `dataset_id_str` is a UUID string. Returns Python's `ReembeddedDataset`
/// as a JSON object with snake_case keys: `embedding_model`,
/// `embedding_dimensions`, `collections` and `rows_embedded`.
///
/// Like Python's, it checks no permission and needs per-dataset storage
/// (`ENABLE_BACKEND_ACCESS_CONTROL`). Run it where nothing else uses the
/// dataset.
///
/// # Errors
/// A refusal that leaves the dataset unchanged (access control off, an id
/// that names no dataset, a truth subspace, an unfinished re-embed with
/// another model, a row without text) is a [`SdkError::Validation`] worded as
/// Python's `str()` of the error (`DatasetNotFoundError` at 404, the others
/// at 422); a
/// failure to reach the dataset's storage is a [`SdkError::Component`];
/// anything else (the embedding provider, the store) is a
/// [`SdkError::Runtime`].
pub async fn reembed_dataset(
    state: &HandleState,
    dataset_id_str: &str,
) -> Result<serde_json::Value, SdkError> {
    let dataset_id = Uuid::parse_str(dataset_id_str)
        .map_err(|e| SdkError::Validation(format!("invalid dataset id UUID: {e}")))?;
    let result = cognee::api::reembed_dataset(&state.cm, dataset_id)
        .await
        .map_err(reembed_error)?;
    serde_json::to_value(&result)
        .map_err(|e| SdkError::Runtime(format!("failed to serialize ReembeddedDataset: {e}")))
}

/// A re-embed failure as a binding error: see [`reembed_dataset`].
pub fn reembed_error(error: ReembedError) -> SdkError {
    match error {
        ReembedError::Storage(error) => SdkError::Component(error),
        refused @ (ReembedError::AccessControlOff
        | ReembedError::DatasetNotFound { .. }
        | ReembedError::TruthSubspace { .. }
        | ReembedError::UnfinishedWithAnotherModel { .. }
        | ReembedError::CollectionNotReembeddable { .. }) => SdkError::Validation(format!(
            "{}: {refused} (Status code: {})",
            refused.python_name(),
            refused.status_code()
        )),
        other => SdkError::Runtime(format!("reembed_dataset failed: {other}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn delete_data_mode_defaults_to_soft() {
        assert!(matches!(delete_mode(&json!({})), DeleteMode::Soft));
        assert!(matches!(
            delete_mode(&serde_json::Value::Null),
            DeleteMode::Soft
        ));
        assert!(matches!(
            delete_mode(&json!({"deleteDatasetIfEmpty": true})),
            DeleteMode::Soft
        ));
        assert!(matches!(
            delete_mode(&json!({"softDelete": true})),
            DeleteMode::Soft
        ));
        assert!(matches!(
            delete_mode(&json!({"softDelete": false})),
            DeleteMode::Hard
        ));
        // Only a JSON `false` is a hard request: falsy non-booleans run Soft.
        assert!(matches!(
            delete_mode(&json!({"softDelete": "false"})),
            DeleteMode::Soft
        ));
        assert!(matches!(
            delete_mode(&json!({"softDelete": 0})),
            DeleteMode::Soft
        ));
    }

    /// A refusal that leaves the dataset unchanged is the caller's, worded
    /// as Python's `str()` of a `CogneeValidationError`; a store failure is
    /// a runtime error.
    #[test]
    fn a_refused_reembed_is_a_validation_error() {
        match reembed_error(ReembedError::AccessControlOff) {
            SdkError::Validation(message) => assert_eq!(
                message,
                "CogneeValidationError: A single dataset cannot be re-embedded with backend \
                 access control off: every dataset shares one vector store. (Status code: 422)"
            ),
            other => panic!("expected a validation error, got {other:?}"),
        }
        let row = ReembedError::CollectionNotReembeddable {
            collection: "Entity_name".to_string(),
            data_point_id: Uuid::nil(),
        };
        assert!(matches!(
            reembed_error(row),
            SdkError::Validation(message) if message.starts_with("CollectionNotReembeddableError: ")
        ));
        let unknown = Uuid::nil();
        match reembed_error(ReembedError::DatasetNotFound {
            dataset_id: unknown,
        }) {
            SdkError::Validation(message) => assert_eq!(
                message,
                format!(
                    "DatasetNotFoundError: Dataset {unknown} does not exist. (Status code: 404)"
                )
            ),
            other => panic!("expected a validation error, got {other:?}"),
        }
        assert!(matches!(
            reembed_error(ReembedError::Embedding("down".to_string())),
            SdkError::Runtime(_)
        ));
    }
}
