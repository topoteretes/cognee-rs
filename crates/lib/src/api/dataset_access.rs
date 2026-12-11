//! Write-level dataset resolution shared by the API facades that write into
//! one dataset the caller names: the background `improve`
//! ([`improve_in_background`](crate::api::improve_in_background)) and the
//! typed-entry `remember` ([`remember_entry`](crate::api::remember_entry)).
//!
//! It is the one-dataset half of Python's write-level resolvers:
//! `resolve_authorized_user_datasets` for a name (the caller's dataset of
//! that name, or a new one created and granted to the caller) and
//! `get_authorized_dataset(user, id, "write")` for an id.
//!
//! With an ACL store the `write` grant is checked through
//! [`AclDb::has_permission_in_tenant`] (roles- and tenant-aware); without one,
//! ownership in the tenant stands in for the grant.

use cognee_core::DatasetLocks;
use cognee_database::{AclDb, DatabaseError, RelationalDb};
use cognee_models::Dataset;
use tracing::info;
use uuid::Uuid;

use crate::api::error::ApiError;

/// Who writes, and through which stores the dataset is resolved.
pub(crate) struct WriteAccess<'a> {
    pub db: &'a dyn RelationalDb,
    /// The ACL the `write` grant is checked (and a created dataset granted)
    /// through; `None` makes ownership stand in for the grant.
    pub acl: Option<&'a dyn AclDb>,
    /// Serializes the find-or-create of a dataset by name.
    pub locks: &'a DatasetLocks,
    pub owner_id: Uuid,
    pub tenant_id: Option<Uuid>,
    /// The human owner of an agent/service caller, granted beside the owner
    /// on a dataset [`Self::by_name_or_create`] creates (Python's
    /// `create_authorized_dataset`). Only with an ACL, and nothing more when
    /// it is the owner. OSS has no user store, so it is granted as given: the
    /// caller passes an already-resolved parent.
    pub parent_user_id: Option<Uuid>,
    /// Wraps a failure of the stores (lookup, permission check, create,
    /// grant) in the calling facade's error variant.
    pub internal: fn(String) -> ApiError,
}

impl WriteAccess<'_> {
    fn failed(&self, what: &str, e: DatabaseError) -> ApiError {
        (self.internal)(format!("{what}: {e}"))
    }

    /// Deny unless the owner holds `write` on `dataset_id` in its tenant.
    async fn require_write(&self, acl: &dyn AclDb, dataset_id: Uuid) -> Result<(), ApiError> {
        let permitted = acl
            .has_permission_in_tenant(self.owner_id, dataset_id, "write", self.tenant_id)
            .await
            .map_err(|e| self.failed("permission check failed", e))?;
        if permitted {
            Ok(())
        } else {
            Err(write_denied(dataset_id))
        }
    }

    /// The dataset `id` names, which the owner must be allowed to write.
    ///
    /// With an ACL the grant is checked first, so an unknown id and a foreign
    /// one both answer [`ApiError::PermissionDenied`]. Without one an unknown
    /// id answers `missing(id)` and a dataset of another owner or tenant
    /// [`ApiError::PermissionDenied`].
    pub(crate) async fn by_id(
        &self,
        id: Uuid,
        missing: impl FnOnce(Uuid) -> ApiError,
    ) -> Result<Dataset, ApiError> {
        if let Some(acl) = self.acl {
            self.require_write(acl, id).await?;
        }
        let dataset = cognee_database::IngestDb::get_dataset(self.db, id)
            .await
            .map_err(|e| self.failed(&format!("dataset lookup failed for '{id}'"), e))?
            .ok_or_else(|| missing(id))?;
        if self.acl.is_none()
            && (dataset.owner_id != self.owner_id || dataset.tenant_id != self.tenant_id)
        {
            return Err(write_denied(id));
        }
        Ok(dataset)
    }

    /// The owner's dataset called `name` in its tenant, which it must be
    /// allowed to write, or a new one created for it (and, with an ACL,
    /// granted to it and to [`Self::parent_user_id`]) as `add` would. An
    /// existing dataset's ACL is left untouched.
    pub(crate) async fn by_name_or_create(&self, name: &str) -> Result<Dataset, ApiError> {
        let (owner_id, tenant_id) = (self.owner_id, self.tenant_id);
        let find = || async {
            cognee_database::IngestDb::get_dataset_by_name_in_tenant(
                self.db, name, owner_id, tenant_id,
            )
            .await
            .map_err(|e| self.failed(&format!("dataset lookup failed for '{name}'"), e))
        };
        if let Some(dataset) = find().await? {
            if let Some(acl) = self.acl {
                self.require_write(acl, dataset.id).await?;
            }
            return Ok(dataset);
        }

        // Create it under the identity lock, so a concurrent create of the
        // same name finds the row instead of colliding.
        let _guard =
            cognee_ingestion::lock_dataset_identity(self.locks, name, owner_id, tenant_id).await;
        if let Some(dataset) = find().await? {
            return Ok(dataset);
        }
        let id = cognee_ingestion::generate_dataset_id(name, owner_id, tenant_id);
        let dataset = cognee_database::IngestDb::create_dataset(
            self.db,
            Dataset::new(name.to_string(), owner_id, tenant_id, id),
        )
        .await
        .map_err(|e| self.failed(&format!("failed to create dataset '{name}'"), e))?;
        if let Some(acl) = self.acl {
            cognee_database::ops::acl::grant_all_permissions_on_dataset_via_trait(
                acl, owner_id, dataset.id,
            )
            .await
            .map_err(|e| self.failed(&format!("failed to grant dataset '{name}'"), e))?;
            if let Some(parent) = self.parent_user_id
                && parent != owner_id
            {
                cognee_database::ops::acl::grant_all_permissions_on_dataset_via_trait(
                    acl, parent, dataset.id,
                )
                .await
                .map_err(|e| {
                    self.failed(
                        &format!("failed to grant dataset '{name}' to the parent user"),
                        e,
                    )
                })?;
            }
        }
        info!(dataset_id = %dataset.id, dataset_name = name, "dataset created for a write");
        Ok(dataset)
    }
}

fn write_denied(dataset_id: Uuid) -> ApiError {
    ApiError::PermissionDenied(format!("write permission denied on dataset '{dataset_id}'"))
}
