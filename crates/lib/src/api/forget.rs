//! Unified deletion API -- `forget()`.
//!
//! Thin wrapper over [`DeleteService`] that maps a user-friendly
//! [`ForgetTarget`] enum to the underlying [`DeleteScope`].
//!
//! Equivalent to Python's `cognee.api.v1.forget.forget()`.

use cognee_database::IngestDb;
use cognee_delete::{DeleteMode, DeleteRequest, DeleteResult, DeleteScope, DeleteService};
use cognee_models::Dataset;
use uuid::Uuid;

use super::error::ApiError;

/// A reference to a dataset, either by human-readable name or by UUID.
///
/// Matches Python's `dataset: Union[str, UUID]` API semantics in
/// `cognee.api.v1.forget.forget()`.
#[derive(Debug, Clone)]
pub enum DatasetRef {
    /// Dataset identified by name — the `owner_id`'s dataset in the caller's
    /// tenant (strict; see [`DatasetRef::resolve`]). Names never reach another
    /// owner's or tenant's dataset.
    Name(String),
    /// Dataset identified by UUID. [`DatasetRef::resolve`] admits it only
    /// when it is the owner's and in the caller's tenant; a by-id reach
    /// through a grant is an `AuthorizedDeleteService` `DatasetById`.
    Id(Uuid),
}

impl DatasetRef {
    /// Resolve this reference to the caller's dataset **in `tenant_id`**.
    ///
    /// - `Name`: the owner's dataset with that name whose tenant equals
    ///   `tenant_id` — strict, `None` matches only a tenant-less row (Python
    ///   `get_dataset_ids.py:30-34`, `get_authorized_dataset_by_name.py:23-25`
    ///   @37f788bd2). A same-named dataset in another tenant never resolves.
    /// - `Id`: the dataset must exist, be owned by `owner_id` and be in
    ///   `tenant_id`.
    ///
    /// # Errors
    /// [`ApiError::InvalidArgument`] when `db` is `None`, or when no such
    /// dataset exists for this owner in this tenant.
    pub async fn resolve(
        &self,
        owner_id: Uuid,
        tenant_id: Option<Uuid>,
        db: Option<&dyn IngestDb>,
    ) -> Result<Dataset, ApiError> {
        let db = db.ok_or_else(|| {
            ApiError::InvalidArgument(
                "db connection required to resolve a dataset reference".to_string(),
            )
        })?;
        match self {
            DatasetRef::Name(name) => db
                .get_dataset_by_name_in_tenant(name, owner_id, tenant_id)
                .await
                .map_err(|e| {
                    ApiError::InvalidArgument(format!("Dataset '{name}' lookup failed: {e}"))
                })?
                .ok_or_else(|| ApiError::InvalidArgument(format!("Dataset '{name}' not found"))),
            DatasetRef::Id(id) => {
                let dataset = db
                    .get_dataset(*id)
                    .await
                    .map_err(|e| {
                        ApiError::InvalidArgument(format!("Dataset {id} lookup failed: {e}"))
                    })?
                    .ok_or_else(|| ApiError::InvalidArgument(format!("Dataset {id} not found")))?;
                // One answer for unknown, foreign and other-tenant ids: no
                // existence oracle on other users' datasets.
                if dataset.owner_id != owner_id || dataset.tenant_id != tenant_id {
                    return Err(ApiError::InvalidArgument(format!("Dataset {id} not found")));
                }
                Ok(dataset)
            }
        }
    }
}

/// What to forget.
#[derive(Debug, Clone)]
pub enum ForgetTarget {
    /// Delete a single data item from a specific dataset. No other row's
    /// pipeline stamps change, except that deleting a code repository from a
    /// dataset that survives marks the dataset's other repositories for
    /// rebuild by the next cognify (Python `datasets.delete_data`).
    Item { data_id: Uuid, dataset: DatasetRef },
    /// Delete an entire dataset (by name or UUID).
    Dataset { dataset: DatasetRef },
    /// Delete the owner's datasets in the caller's tenant, one after another
    /// by id, stopping at the first failure (Python `datasets.delete_all`).
    All,
    /// Wipe graph+vector for a dataset, keep files + Data/Dataset rows, and
    /// remove every pipeline's stamp for the dataset from its rows. Mirrors
    /// Python's `dataset_memory_only` forget target.
    DatasetMemoryOnly { dataset: DatasetRef },
    /// Same, for a single data item, which loses only its `indexing_pipeline`
    /// and `cognify_pipeline` stamps (Python's `data_item_memory_only`).
    DataItemMemoryOnly { data_id: Uuid, dataset: DatasetRef },
}

/// Summary of a forget operation.
#[derive(Debug, Clone)]
pub struct ForgetResult {
    pub target: String,
    pub delete_result: DeleteResult,
}

/// Unified deletion entry point.
///
/// # Arguments
/// * `target` - What to delete (item, dataset, or everything).
/// * `owner_id` - The owner whose data is affected.
/// * `tenant_id` - The caller's tenant. Dataset references resolve only
///   among the owner's datasets in this tenant (strict, `None` ⇔ tenant-less;
///   see [`DatasetRef::resolve`]) and are then deleted **by id**, so a
///   same-named dataset in another tenant is never touched.
///   [`ForgetTarget::All`] is tenant-scoped too: it deletes the owner's
///   datasets in this tenant (`DeleteScope::User { owner_id, tenant_id }`),
///   one after another **by id**, and stops at the first failure with
///   [`DeleteError::Partial`](cognee_delete::DeleteError::Partial) — Python's
///   `_forget_everything` → `datasets.delete_all(user)`
///   (`cognee/api/v1/forget/forget.py:191-205@37f788bd2`,
///   `cognee/api/v1/datasets/datasets.py:316-323@37f788bd2`). Unlike Python
///   it does not prune the whole session cache: a global prune from a
///   per-tenant forget is unsafe in a multi-tenant deployment.
/// * `delete_service` - Pre-configured [`DeleteService`] with all backends.
/// * `db` - Database connection for dataset resolution. Required for every
///   target that references a dataset (by name or id); unused by
///   [`ForgetTarget::All`].
///
/// # Errors
/// Returns [`ApiError::InvalidArgument`] if the dataset cannot be found,
/// or [`ApiError::Delete`] if the underlying delete operation fails.
pub async fn forget(
    target: ForgetTarget,
    owner_id: Uuid,
    tenant_id: Option<Uuid>,
    delete_service: &DeleteService,
    db: Option<&dyn IngestDb>,
) -> Result<ForgetResult, ApiError> {
    // Mirrors Python `send_telemetry("cognee.forget", ...)` from
    // cognee/api/v1/forget/forget.py:79.
    #[cfg(feature = "telemetry")]
    {
        let (target_label, dataset_dbg, data_id_dbg) = match &target {
            ForgetTarget::Item { data_id, dataset } => {
                ("data_item", format!("{dataset:?}"), data_id.to_string())
            }
            ForgetTarget::Dataset { dataset } => ("dataset", format!("{dataset:?}"), String::new()),
            ForgetTarget::All => ("everything", String::new(), String::new()),
            ForgetTarget::DatasetMemoryOnly { dataset } => {
                ("dataset_memory_only", format!("{dataset:?}"), String::new())
            }
            ForgetTarget::DataItemMemoryOnly { data_id, dataset } => (
                "data_item_memory_only",
                format!("{dataset:?}"),
                data_id.to_string(),
            ),
        };
        cognee_telemetry::send_telemetry(
            "cognee.forget",
            owner_id,
            Some(serde_json::json!({
                "target": target_label,
                "dataset": dataset_dbg,
                "data_id": data_id_dbg,
                "cognee_version": env!("CARGO_PKG_VERSION"),
            })),
        );
    }

    let (scope, memory_only, label) = match target {
        ForgetTarget::Item { data_id, dataset } => {
            let ds = dataset.resolve(owner_id, tenant_id, db).await?;
            let scope = DeleteScope::DataInDataset {
                dataset_id: ds.id,
                data_id,
                delete_dataset_if_empty: false,
            };
            (scope, false, format!("item:{data_id}"))
        }
        ForgetTarget::Dataset { dataset } => {
            let ds = dataset.resolve(owner_id, tenant_id, db).await?;
            let scope = DeleteScope::DatasetById { dataset_id: ds.id };
            (scope, false, format!("dataset:{}", ds.name))
        }
        ForgetTarget::All => {
            let scope = DeleteScope::User {
                owner_id,
                tenant_id,
            };
            (scope, false, "all".to_string())
        }
        ForgetTarget::DatasetMemoryOnly { dataset } => {
            let ds = dataset.resolve(owner_id, tenant_id, db).await?;
            let scope = DeleteScope::DatasetById { dataset_id: ds.id };
            (scope, true, format!("dataset_memory_only:{}", ds.name))
        }
        ForgetTarget::DataItemMemoryOnly { data_id, dataset } => {
            let ds = dataset.resolve(owner_id, tenant_id, db).await?;
            let scope = DeleteScope::DataInDataset {
                dataset_id: ds.id,
                data_id,
                delete_dataset_if_empty: false,
            };
            (scope, true, format!("data_item_memory_only:{data_id}"))
        }
    };

    let request = build_delete_request(scope, memory_only);

    let delete_result = delete_service.execute(&request).await?;

    Ok(ForgetResult {
        target: label,
        delete_result,
    })
}

/// Build the [`DeleteRequest`] for a `forget` operation.
///
/// Extracted so the delete mode choice can be unit-tested independently of the
/// async scope-resolution logic.
fn build_delete_request(scope: DeleteScope, memory_only: bool) -> DeleteRequest {
    DeleteRequest {
        scope,
        // Python `datasets.delete_data` defaults mode="soft" and warns hard is
        // dangerous (datasets.py:147). Match the safer default.
        mode: DeleteMode::Soft,
        memory_only,
    }
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code — panics are acceptable failures"
)]
mod tests {
    use super::*;

    #[test]
    fn forget_target_debug_format() {
        let target = ForgetTarget::All;
        let debug_str = format!("{target:?}");
        assert!(debug_str.contains("All"));
    }

    #[test]
    fn forget_target_item_holds_fields() {
        let id = Uuid::new_v4();
        let target = ForgetTarget::Item {
            data_id: id,
            dataset: DatasetRef::Name("test_ds".to_string()),
        };
        match target {
            ForgetTarget::Item { data_id, dataset } => {
                assert_eq!(data_id, id);
                match dataset {
                    DatasetRef::Name(name) => assert_eq!(name, "test_ds"),
                    _ => panic!("expected Name variant"),
                }
            }
            _ => panic!("expected Item variant"),
        }
    }

    #[test]
    fn forget_target_dataset_uuid_variant_debug() {
        // Ensure the new UUID variant round-trips through Debug.
        let id = Uuid::new_v4();
        let target = ForgetTarget::Dataset {
            dataset: DatasetRef::Id(id),
        };
        let dbg = format!("{target:?}");
        assert!(dbg.contains("Dataset"), "debug: {dbg}");
        assert!(dbg.contains("Id"), "debug: {dbg}");
    }
}
