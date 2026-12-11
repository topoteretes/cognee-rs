//! In-memory mock implementation of [`AclDb`] for testing.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "mock infrastructure — panics are acceptable"
)]

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use cognee_database::{AclDb, DatabaseError};
use tokio::sync::Notify;
use uuid::Uuid;

/// A `HashMap`-backed mock ACL database for unit and integration tests.
///
/// Thread-safe via `Mutex`. The inner store is a set of
/// `(principal_id, dataset_id, permission_name)` tuples, exactly like the
/// production `acls` table: a *principal* may be a user, a role, or a
/// tenant, and [`AclDb::grant_permission`] does not care which.
///
/// What makes the two halves of the [`AclDb`] trait observably different
/// here is **membership**. [`MockAclDb::add_user_to_tenant`] and
/// [`MockAclDb::add_user_to_role`] record which tenants a user belongs to
/// and which roles it holds. The plain `has_permission` /
/// `authorized_dataset_ids` consult only rows whose `principal_id` is the
/// caller itself; [`AclDb::authorized_dataset_ids_with_roles`],
/// [`AclDb::authorized_dataset_ids_in_tenant`] and
/// [`AclDb::has_permission_in_tenant`] (not overridden here, so the trait's
/// default body is what tests exercise) additionally consult rows granted to
/// any tenant or role the caller is a member of. A test that grants `delete`
/// to a *role* and then calls a code path as a *user* therefore passes only
/// if that path uses a roles-aware method — which is the property the mock
/// exists to make testable.
///
/// Divergences from Python `get_all_user_permission_datasets` that this
/// mock does **not** model (it has no dataset table or user table):
/// - Python only walks roles inside the tenant loop, so a user with zero
///   tenants gets no role grants at all. Here role membership counts on
///   its own.
/// - Python drops every result whose `dataset.tenant_id != user.tenant_id`
///   (`get_all_user_permission_datasets.py:49-53@37f788bd2`). The mock has no
///   dataset rows: [`AclDb::authorized_dataset_ids_in_tenant`] (and so
///   [`AclDb::has_permission_in_tenant`]) applies that filter against tenants
///   registered with [`MockAclDb::set_dataset_tenant`]; a dataset never
///   registered has no tenant. The other methods ignore dataset tenants.
pub struct MockAclDb {
    /// Set of granted permissions: (principal_id, dataset_id, permission_name).
    grants: Mutex<HashSet<(Uuid, Uuid, String)>>,
    /// Set of principals: (principal_id, principal_type).
    principals: Mutex<HashSet<(Uuid, String)>>,
    /// user_id → tenant ids the user belongs to.
    tenant_memberships: Mutex<HashMap<Uuid, HashSet<Uuid>>>,
    /// user_id → role ids the user holds.
    role_memberships: Mutex<HashMap<Uuid, HashSet<Uuid>>>,
    /// dataset_id → the dataset's tenant, for the tenant-aware listing.
    dataset_tenants: Mutex<HashMap<Uuid, Uuid>>,
    /// When set, [`AclDb::grant_permission`] returns this error instead of
    /// recording the grant. See [`MockAclDb::failing_grants`].
    grant_failure: Option<String>,
    /// When set, only this permission name fails to grant; the others are
    /// recorded normally. See [`MockAclDb::failing_grant_of`].
    grant_failure_only: Option<String>,
    /// When set, every grant to this principal fails; the others are
    /// recorded normally. See [`MockAclDb::failing_grants_to`].
    grant_failure_for: Option<Uuid>,
    /// When true, [`AclDb::revoke_permission`] fails as well — the realistic
    /// shape of an unreachable ACL store, where cleanup cannot succeed either.
    revokes_fail: bool,
    /// When set, the *first* [`AclDb::grant_permission`] call parks until the
    /// paired [`GrantGate`] releases it. See [`MockAclDb::with_gated_first_grant`].
    grant_gate: Option<Arc<GateState>>,
}

/// Shared rendezvous behind [`MockAclDb::with_gated_first_grant`].
#[derive(Debug, Default)]
struct GateState {
    /// Notified once a grant has parked, so a test can wait for the window to
    /// be open instead of sleeping and hoping.
    entered: Notify,
    /// Notified by the test to let the parked grant continue.
    release: Notify,
    /// Only the first grant parks; later ones run straight through.
    used: AtomicBool,
}

/// Test-side handle to a [`MockAclDb`] whose first grant parks.
///
/// Exists so a test can drive a *deterministic* interleaving of two requests
/// through the window between a dataset row's insert and its ACL grant —
/// the window SDK-636 is about. Racing two spawned requests and hoping they
/// overlap would make the test prove nothing on the runs where they did not.
#[derive(Clone, Debug)]
pub struct GrantGate {
    state: Arc<GateState>,
}

impl GrantGate {
    /// Wait until a `grant_permission` call has parked inside the mock.
    ///
    /// Resolves immediately if one already has — the underlying `Notify`
    /// stores the permit — so there is no ordering requirement between the
    /// request being spawned and this being awaited.
    pub async fn wait_until_parked(&self) {
        self.state.entered.notified().await;
    }

    /// Let the parked grant continue.
    pub fn release(&self) {
        self.state.release.notify_one();
    }
}

impl MockAclDb {
    pub fn new() -> Self {
        Self {
            grants: Mutex::new(HashSet::new()),
            principals: Mutex::new(HashSet::new()),
            tenant_memberships: Mutex::new(HashMap::new()),
            role_memberships: Mutex::new(HashMap::new()),
            dataset_tenants: Mutex::new(HashMap::new()),
            grant_failure: None,
            grant_failure_only: None,
            grant_failure_for: None,
            revokes_fail: false,
            grant_gate: None,
        }
    }

    /// A mock whose [`AclDb::grant_permission`] always fails with `reason`.
    ///
    /// Models the production case a best-effort grant used to hide: the
    /// dataset row is written, the ACL row is not, and the owner then cannot
    /// read their own dataset because `readable_dataset_ids` consults the ACL
    /// alone. Every create path must surface that as a failed create.
    pub fn failing_grants(reason: &str) -> Self {
        Self {
            grant_failure: Some(reason.to_string()),
            ..Self::new()
        }
    }

    /// A mock where only `permission_name` fails to grant — the others land.
    ///
    /// [`failing_grants`](Self::failing_grants) fails everything, so no partial
    /// grant is ever written and a caller's compensating revoke loop is a no-op
    /// under it. This models the state that actually needs cleaning up: a
    /// helper that grants in sequence got some rows in before it failed.
    pub fn failing_grant_of(permission_name: &str) -> Self {
        Self {
            grant_failure_only: Some(permission_name.to_string()),
            ..Self::new()
        }
    }

    /// A mock where every grant to `principal_id` fails — the others land.
    ///
    /// Models a second grantee failing after the first was granted (an agent
    /// caller's parent user after the owner).
    pub fn failing_grants_to(principal_id: Uuid) -> Self {
        Self {
            grant_failure_for: Some(principal_id),
            ..Self::new()
        }
    }

    /// Also fail every [`AclDb::revoke_permission`].
    ///
    /// The realistic unreachable-ACL-store shape: whatever broke the grant
    /// breaks the cleanup too, so a caller must not assume its compensation
    /// succeeded.
    pub fn with_failing_revokes(mut self) -> Self {
        self.revokes_fail = true;
        self
    }

    /// Park the first [`AclDb::grant_permission`] call until the returned
    /// [`GrantGate`] releases it; later calls proceed normally.
    ///
    /// This is what makes the create-and-grant window observable. A dataset
    /// row is written before its ACL rows and may still be rolled back, so
    /// "what does a second request see in between?" is a real question with a
    /// real wrong answer — and one that cannot be asked at all unless a test
    /// can hold the first request inside the window. Composes with the failure
    /// modes above: gate a `failing_grants` mock to drive the rollback arm.
    pub fn with_gated_first_grant(mut self) -> (Self, GrantGate) {
        let state = Arc::new(GateState::default());
        self.grant_gate = Some(Arc::clone(&state));
        (self, GrantGate { state })
    }

    /// Return the number of ACL grants currently stored.
    pub fn grant_count(&self) -> usize {
        let grants = self.grants.lock().unwrap(); // lock poison is unrecoverable
        grants.len()
    }

    /// Return the number of principals currently stored.
    pub fn principal_count(&self) -> usize {
        let principals = self.principals.lock().unwrap(); // lock poison is unrecoverable
        principals.len()
    }

    /// Check if a specific grant exists.
    pub fn has_grant(&self, principal_id: Uuid, dataset_id: Uuid, permission_name: &str) -> bool {
        let grants = self.grants.lock().unwrap(); // lock poison is unrecoverable
        grants.contains(&(principal_id, dataset_id, permission_name.to_string()))
    }

    /// Remove all grants for a specific dataset (simulates CASCADE DELETE).
    pub fn cascade_delete_dataset(&self, dataset_id: Uuid) {
        let mut grants = self.grants.lock().unwrap(); // lock poison is unrecoverable
        grants.retain(|(_, ds_id, _)| *ds_id != dataset_id);
    }

    /// Record that `user_id` belongs to `tenant_id`.
    ///
    /// Grants made to `tenant_id` (via [`AclDb::grant_permission`] with the
    /// tenant id as the principal) become visible to `user_id` through the
    /// roles-aware methods only (`authorized_dataset_ids_with_roles`,
    /// `authorized_dataset_ids_in_tenant`, `has_permission_in_tenant`). Also
    /// registers `tenant_id` as a `"tenant"` principal.
    pub fn add_user_to_tenant(&self, user_id: Uuid, tenant_id: Uuid) {
        {
            let mut principals = self.principals.lock().unwrap(); // lock poison is unrecoverable
            principals.insert((tenant_id, "tenant".to_string()));
        }
        let mut memberships = self.tenant_memberships.lock().unwrap(); // lock poison is unrecoverable
        memberships.entry(user_id).or_default().insert(tenant_id);
    }

    /// Record that `dataset_id` belongs to `tenant_id`, for
    /// [`AclDb::authorized_dataset_ids_in_tenant`] and
    /// [`AclDb::has_permission_in_tenant`]. Datasets never registered have no
    /// tenant.
    pub fn set_dataset_tenant(&self, dataset_id: Uuid, tenant_id: Uuid) {
        self.dataset_tenants
            .lock()
            .unwrap() // lock poison is unrecoverable
            .insert(dataset_id, tenant_id);
    }

    /// Record that `user_id` holds `role_id`.
    ///
    /// Grants made to `role_id` (via [`AclDb::grant_permission`] with the
    /// role id as the principal) become visible to `user_id` through the
    /// roles-aware methods only. Also registers `role_id` as a `"role"`
    /// principal.
    pub fn add_user_to_role(&self, user_id: Uuid, role_id: Uuid) {
        {
            let mut principals = self.principals.lock().unwrap(); // lock poison is unrecoverable
            principals.insert((role_id, "role".to_string()));
        }
        let mut memberships = self.role_memberships.lock().unwrap(); // lock poison is unrecoverable
        memberships.entry(user_id).or_default().insert(role_id);
    }

    /// Every principal id whose grants `user_id` inherits, in the trait's
    /// documented resolution order: the user itself, then its tenants, then
    /// the roles it holds *in those tenants*.
    ///
    /// Roles are gated on tenant membership on purpose. `AclDb`'s contract
    /// (`crates/database/src/traits/acl_db.rs`) says "Role-level ACL for each
    /// role the user holds **in those tenants**", and Python nests its role
    /// walk inside the tenant loop
    /// (`get_all_user_permission_datasets.py`), so a user belonging to no
    /// tenant inherits nothing from roles. A mock that granted role access
    /// without tenant membership would be *more permissive than the contract*,
    /// and any test relying on it would certify a scenario a conforming
    /// backend denies — passing here and failing in production.
    fn inherited_principals(&self, user_id: Uuid) -> Vec<Uuid> {
        let mut principals = vec![user_id];
        let tenants: Vec<Uuid> = {
            let memberships = self.tenant_memberships.lock().unwrap(); // lock poison is unrecoverable
            memberships
                .get(&user_id)
                .map(|ids| ids.iter().copied().collect())
                .unwrap_or_default()
        };
        principals.extend(tenants.iter().copied());
        // No tenants, no roles — see the note above.
        if !tenants.is_empty() {
            let roles = self.role_memberships.lock().unwrap(); // lock poison is unrecoverable
            if let Some(ids) = roles.get(&user_id) {
                principals.extend(ids.iter().copied());
            }
        }
        principals
    }
}

impl Default for MockAclDb {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl AclDb for MockAclDb {
    async fn has_permission(
        &self,
        principal_id: Uuid,
        dataset_id: Uuid,
        permission_name: &str,
    ) -> Result<bool, DatabaseError> {
        let grants = self.grants.lock().unwrap(); // lock poison is unrecoverable
        Ok(grants.contains(&(principal_id, dataset_id, permission_name.to_string())))
    }

    async fn authorized_dataset_ids(
        &self,
        principal_id: Uuid,
        permission_name: &str,
    ) -> Result<Vec<Uuid>, DatabaseError> {
        let grants = self.grants.lock().unwrap(); // lock poison is unrecoverable
        let ids: Vec<Uuid> = grants
            .iter()
            .filter(|(pid, _, pname)| *pid == principal_id && pname == permission_name)
            .map(|(_, ds_id, _)| *ds_id)
            .collect();
        Ok(ids)
    }

    async fn grant_permission(
        &self,
        principal_id: Uuid,
        dataset_id: Uuid,
        permission_name: &str,
    ) -> Result<(), DatabaseError> {
        // Park before the failure branches, so gating a failing mock still
        // holds the caller inside the window rather than failing it instantly.
        if let Some(gate) = &self.grant_gate
            && !gate.used.swap(true, Ordering::SeqCst)
        {
            gate.entered.notify_one();
            gate.release.notified().await;
        }
        if let Some(reason) = &self.grant_failure {
            return Err(DatabaseError::QueryError(reason.clone()));
        }
        if self.grant_failure_for == Some(principal_id) {
            return Err(DatabaseError::QueryError(format!(
                "simulated failure granting '{permission_name}' to {principal_id}"
            )));
        }
        if self.grant_failure_only.as_deref() == Some(permission_name) {
            return Err(DatabaseError::QueryError(format!(
                "simulated failure granting '{permission_name}'"
            )));
        }
        let mut grants = self.grants.lock().unwrap(); // lock poison is unrecoverable
        grants.insert((principal_id, dataset_id, permission_name.to_string()));
        Ok(())
    }

    async fn revoke_permission(
        &self,
        principal_id: Uuid,
        dataset_id: Uuid,
        permission_name: &str,
    ) -> Result<(), DatabaseError> {
        if self.revokes_fail {
            return Err(DatabaseError::QueryError(format!(
                "simulated failure revoking '{permission_name}'"
            )));
        }
        let mut grants = self.grants.lock().unwrap(); // lock poison is unrecoverable
        grants.remove(&(principal_id, dataset_id, permission_name.to_string()));
        Ok(())
    }

    async fn ensure_principal(
        &self,
        principal_id: Uuid,
        principal_type: &str,
    ) -> Result<(), DatabaseError> {
        let mut principals = self.principals.lock().unwrap(); // lock poison is unrecoverable
        principals.insert((principal_id, principal_type.to_string()));
        Ok(())
    }

    async fn authorized_dataset_ids_with_roles(
        &self,
        user_id: Uuid,
        permission_name: &str,
    ) -> Result<Vec<Uuid>, DatabaseError> {
        let principals = self.inherited_principals(user_id);
        let grants = self.grants.lock().unwrap(); // lock poison is unrecoverable
        // Deduplicate: the same dataset may be granted to the user directly
        // and to one of its roles or tenants (the trait promises a deduped
        // result, as does Python's `unique.setdefault(dataset.id, ...)`).
        let mut seen = HashSet::new();
        let ids: Vec<Uuid> = grants
            .iter()
            .filter(|(pid, _, pname)| principals.contains(pid) && pname == permission_name)
            .map(|(_, ds_id, _)| *ds_id)
            .filter(|ds_id| seen.insert(*ds_id))
            .collect();
        Ok(ids)
    }

    async fn authorized_dataset_ids_in_tenant(
        &self,
        user_id: Uuid,
        permission_name: &str,
        tenant_id: Option<Uuid>,
    ) -> Result<Vec<Uuid>, DatabaseError> {
        let ids = self
            .authorized_dataset_ids_with_roles(user_id, permission_name)
            .await?;
        let tenants = self.dataset_tenants.lock().unwrap(); // lock poison is unrecoverable
        Ok(ids
            .into_iter()
            .filter(|id| tenants.get(id).copied() == tenant_id)
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The property every consumer test relies on: a grant to a role or a
    /// tenant is visible to a member only through the roles-aware methods
    /// (`authorized_dataset_ids_with_roles`, `has_permission_in_tenant`). If
    /// this ever regresses to delegation, tests that switch a call site from
    /// the plain variant become vacuous.
    #[tokio::test]
    async fn with_roles_variants_see_role_and_tenant_grants_plain_ones_do_not() {
        let acl = MockAclDb::new();
        let user = Uuid::new_v4();
        let role = Uuid::new_v4();
        let tenant = Uuid::new_v4();
        let via_role = Uuid::new_v4();
        let via_tenant = Uuid::new_v4();
        let direct = Uuid::new_v4();

        acl.add_user_to_role(user, role);
        acl.add_user_to_tenant(user, tenant);
        acl.grant_permission(role, via_role, "read").await.unwrap();
        acl.grant_permission(tenant, via_tenant, "read")
            .await
            .unwrap();
        acl.grant_permission(user, direct, "read").await.unwrap();

        // Plain: direct only.
        assert!(acl.has_permission(user, direct, "read").await.unwrap());
        assert!(!acl.has_permission(user, via_role, "read").await.unwrap());
        assert!(!acl.has_permission(user, via_tenant, "read").await.unwrap());
        assert_eq!(
            acl.authorized_dataset_ids(user, "read").await.unwrap(),
            vec![direct]
        );

        // Roles-aware: direct ∪ tenant ∪ role.
        assert!(
            acl.has_permission_in_tenant(user, direct, "read", None)
                .await
                .unwrap()
        );
        assert!(
            acl.has_permission_in_tenant(user, via_role, "read", None)
                .await
                .unwrap()
        );
        assert!(
            acl.has_permission_in_tenant(user, via_tenant, "read", None)
                .await
                .unwrap()
        );
        let mut all = acl
            .authorized_dataset_ids_with_roles(user, "read")
            .await
            .unwrap();
        all.sort();
        let mut expected = vec![direct, via_role, via_tenant];
        expected.sort();
        assert_eq!(all, expected);
    }

    /// The tenant gate in `inherited_principals`. `AclDb`'s contract scopes
    /// role grants to "each role the user holds **in those tenants**", so a
    /// user who holds a role but belongs to no tenant must inherit nothing
    /// from it. Without this test the gate is invisible: every other case
    /// here grants tenant membership alongside the role, so removing the
    /// gate leaves them all green while the mock silently becomes more
    /// permissive than any conforming backend.
    #[tokio::test]
    async fn a_role_grant_confers_nothing_without_tenant_membership() {
        let acl = MockAclDb::new();
        let tenantless = Uuid::new_v4();
        let role = Uuid::new_v4();
        let via_role = Uuid::new_v4();

        // A role membership and a grant to that role — but no tenant.
        acl.add_user_to_role(tenantless, role);
        acl.grant_permission(role, via_role, "read").await.unwrap();

        assert!(
            !acl.has_permission_in_tenant(tenantless, via_role, "read", None)
                .await
                .unwrap(),
            "a role grant must not reach a user who belongs to no tenant"
        );
        assert!(
            acl.authorized_dataset_ids_with_roles(tenantless, "read")
                .await
                .unwrap()
                .is_empty(),
            "enumeration must agree with the point check"
        );

        // Joining any tenant activates the role the user already held.
        acl.add_user_to_tenant(tenantless, Uuid::new_v4());
        assert!(
            acl.has_permission_in_tenant(tenantless, via_role, "read", None)
                .await
                .unwrap(),
            "once the user is in a tenant, the role grant applies"
        );
    }

    #[tokio::test]
    async fn with_roles_respects_permission_name_and_membership() {
        let acl = MockAclDb::new();
        let member = Uuid::new_v4();
        let stranger = Uuid::new_v4();
        let role = Uuid::new_v4();
        let ds = Uuid::new_v4();

        // Both users belong to a tenant: role inheritance is gated on tenant
        // membership, so without this the role below is ignored and every
        // assertion here would hold even if role grants were broken outright.
        acl.add_user_to_tenant(member, Uuid::new_v4());
        acl.add_user_to_tenant(stranger, Uuid::new_v4());
        acl.add_user_to_role(member, role);
        acl.grant_permission(role, ds, "delete").await.unwrap();

        // The grant that does exist is visible — this is what makes the
        // negatives below meaningful rather than vacuous.
        assert!(
            acl.has_permission_in_tenant(member, ds, "delete", None)
                .await
                .unwrap()
        );
        // Wrong permission name on the same role grant does not count.
        assert!(
            !acl.has_permission_in_tenant(member, ds, "read", None)
                .await
                .unwrap()
        );
        // A user who does not hold the role gets nothing from it, even though
        // they too belong to a tenant.
        assert!(
            !acl.has_permission_in_tenant(stranger, ds, "delete", None)
                .await
                .unwrap()
        );
        assert!(
            acl.authorized_dataset_ids_with_roles(stranger, "delete")
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn with_roles_deduplicates_a_dataset_granted_both_directly_and_via_role() {
        let acl = MockAclDb::new();
        let user = Uuid::new_v4();
        let role = Uuid::new_v4();
        let shared = Uuid::new_v4();
        let role_only = Uuid::new_v4();

        // Tenant membership is what activates the role grant at all.
        acl.add_user_to_tenant(user, Uuid::new_v4());
        acl.add_user_to_role(user, role);
        // `shared` is granted twice over; `role_only` just once, via the role.
        acl.grant_permission(user, shared, "read").await.unwrap();
        acl.grant_permission(role, shared, "read").await.unwrap();
        acl.grant_permission(role, role_only, "read").await.unwrap();

        // `role_only` is what makes this test able to fail: asserting solely
        // on the doubly-granted id cannot tell deduplication apart from the
        // role being dropped, since both yield exactly one id.
        let mut got = acl
            .authorized_dataset_ids_with_roles(user, "read")
            .await
            .unwrap();
        got.sort();
        let mut expected = vec![shared, role_only];
        expected.sort();
        assert_eq!(got, expected, "each id exactly once, role grants included");
    }

    #[tokio::test]
    async fn the_tenant_variant_keeps_only_datasets_of_that_exact_tenant() {
        let acl = MockAclDb::new();
        let user = Uuid::new_v4();
        let tenant = Uuid::new_v4();
        let in_tenant = Uuid::new_v4();
        let elsewhere = Uuid::new_v4();
        let untenanted = Uuid::new_v4();
        for dataset in [in_tenant, elsewhere, untenanted] {
            acl.grant_permission(user, dataset, "read").await.unwrap();
        }
        acl.set_dataset_tenant(in_tenant, tenant);
        acl.set_dataset_tenant(elsewhere, Uuid::new_v4());

        assert_eq!(
            acl.authorized_dataset_ids_in_tenant(user, "read", Some(tenant))
                .await
                .unwrap(),
            vec![in_tenant]
        );
        assert_eq!(
            acl.authorized_dataset_ids_in_tenant(user, "read", None)
                .await
                .unwrap(),
            vec![untenanted]
        );
    }

    /// W1: a grant on a dataset that lives in another tenant does not admit
    /// the per-id check — for every permission type — exactly like Python's
    /// `get_specific_user_permission_datasets` intersecting with the
    /// tenant-filtered set (`get_specific_user_permission_datasets.py:27-38`,
    /// `get_all_user_permission_datasets.py:49-53` @37f788bd2).
    #[tokio::test]
    async fn tenant_point_check_denies_a_grant_on_another_tenants_dataset() {
        let acl = MockAclDb::new();
        let user = Uuid::new_v4();
        let t1 = Uuid::new_v4();
        let t2 = Uuid::new_v4();
        let ds = Uuid::new_v4();
        acl.set_dataset_tenant(ds, t2);
        for perm in ["read", "write", "delete"] {
            acl.grant_permission(user, ds, perm).await.unwrap();
            assert!(
                !acl.has_permission_in_tenant(user, ds, perm, Some(t1))
                    .await
                    .unwrap(),
                "{perm}: a grant in T2 must not admit a T1 caller"
            );
            assert!(
                !acl.has_permission_in_tenant(user, ds, perm, None)
                    .await
                    .unwrap(),
                "{perm}: a grant in T2 must not admit a tenant-less caller"
            );
            assert!(
                acl.has_permission_in_tenant(user, ds, perm, Some(t2))
                    .await
                    .unwrap(),
                "{perm}: the same grant admits a T2 caller"
            );
        }
    }

    #[tokio::test]
    async fn tenant_point_check_reaches_role_and_tenant_grants_in_the_same_tenant() {
        let acl = MockAclDb::new();
        let user = Uuid::new_v4();
        let t1 = Uuid::new_v4();
        let t2 = Uuid::new_v4();
        let role = Uuid::new_v4();
        let via_role = Uuid::new_v4();
        let via_tenant = Uuid::new_v4();
        acl.add_user_to_tenant(user, t1);
        acl.add_user_to_role(user, role);
        acl.set_dataset_tenant(via_role, t1);
        acl.set_dataset_tenant(via_tenant, t1);
        acl.grant_permission(role, via_role, "read").await.unwrap();
        acl.grant_permission(t1, via_tenant, "read").await.unwrap();

        for ds in [via_role, via_tenant] {
            assert!(
                acl.has_permission_in_tenant(user, ds, "read", Some(t1))
                    .await
                    .unwrap()
            );
            assert!(
                !acl.has_permission_in_tenant(user, ds, "read", Some(t2))
                    .await
                    .unwrap()
            );
        }
    }

    /// `None` ⇔ NULL: a tenant-less caller reaches only tenant-less datasets
    /// (`dataset.tenant_id == user.tenant_id` with both `None`,
    /// `get_all_user_permission_datasets.py:49-53@37f788bd2`).
    #[tokio::test]
    async fn tenantless_point_check_admits_only_tenantless_datasets() {
        let acl = MockAclDb::new();
        let user = Uuid::new_v4();
        let t1 = Uuid::new_v4();
        let untenanted = Uuid::new_v4();
        let tenanted = Uuid::new_v4();
        acl.set_dataset_tenant(tenanted, t1);
        acl.grant_permission(user, untenanted, "read")
            .await
            .unwrap();
        acl.grant_permission(user, tenanted, "read").await.unwrap();

        assert!(
            acl.has_permission_in_tenant(user, untenanted, "read", None)
                .await
                .unwrap()
        );
        assert!(
            !acl.has_permission_in_tenant(user, tenanted, "read", None)
                .await
                .unwrap()
        );
        assert!(
            !acl.has_permission_in_tenant(user, untenanted, "read", Some(t1))
                .await
                .unwrap()
        );
        assert!(
            acl.has_permission_in_tenant(user, tenanted, "read", Some(t1))
                .await
                .unwrap()
        );
    }

    /// The default point check is defined as membership in the tenant
    /// listing; pin that they agree on a mixed fixture, unknown ids included.
    #[tokio::test]
    async fn point_check_agrees_with_the_tenant_listing() {
        let acl = MockAclDb::new();
        let user = Uuid::new_v4();
        let t1 = Uuid::new_v4();
        let t2 = Uuid::new_v4();
        let role = Uuid::new_v4();
        acl.add_user_to_tenant(user, t1);
        acl.add_user_to_role(user, role);

        let direct_t1 = Uuid::new_v4();
        let role_t2 = Uuid::new_v4();
        let tenant_null = Uuid::new_v4();
        let ungranted_t1 = Uuid::new_v4();
        let unknown = Uuid::new_v4();
        acl.set_dataset_tenant(direct_t1, t1);
        acl.set_dataset_tenant(role_t2, t2);
        acl.set_dataset_tenant(ungranted_t1, t1);
        acl.grant_permission(user, direct_t1, "read").await.unwrap();
        acl.grant_permission(role, role_t2, "read").await.unwrap();
        acl.grant_permission(t1, tenant_null, "read").await.unwrap();

        for tenant in [None, Some(t1), Some(t2)] {
            let listed = acl
                .authorized_dataset_ids_in_tenant(user, "read", tenant)
                .await
                .unwrap();
            for ds in [direct_t1, role_t2, tenant_null, ungranted_t1, unknown] {
                assert_eq!(
                    acl.has_permission_in_tenant(user, ds, "read", tenant)
                        .await
                        .unwrap(),
                    listed.contains(&ds),
                    "point check and listing disagree for {ds} in {tenant:?}"
                );
            }
            assert!(
                !acl.has_permission_in_tenant(user, unknown, "read", tenant)
                    .await
                    .unwrap()
            );
        }
    }
}
