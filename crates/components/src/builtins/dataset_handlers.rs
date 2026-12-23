//! Built-in dataset database handlers for the embedded and in-memory
//! backends: `ladybug` / `kuzu` (graph), `lancedb` (vector) and `memory`.
//!
//! Python's `LadybugDatasetDatabaseHandler` and `LanceDBDatasetDatabaseHandler`
//! keep every dataset's store under `{system_root}/databases/{owner_id}/`, named
//! after the dataset: `{dataset_id}.lbug` (`.pkl` for `kuzu`) and
//! `{dataset_id}.lance.db`. These use the same layout, so a system root is
//! interchangeable between the SDKs.

use std::path::{Path, PathBuf};

use async_trait::async_trait;
use cognee_database::RelationalDb;
use uuid::Uuid;

use crate::context::BackendBuildContext;
use crate::dataset_storage::{DatasetDatabaseHandler, HandlerKind, HandlerRecord, MEMORY_HANDLER};
use crate::error::ComponentError;

/// `{system_root}/databases/{owner_id}`: where an owner's embedded dataset
/// stores live.
fn owner_databases_dir(base: &BackendBuildContext, owner_id: Uuid) -> PathBuf {
    base.system_root_directory
        .join("databases")
        .join(owner_id.to_string())
}

/// Probe of the embedded handlers: `{system_root}/databases` exists (created
/// if missing, as the handlers create it on first use) and is a writable
/// directory. Writes no file: the check is the directory's metadata.
async fn probe_databases_dir(base: &BackendBuildContext) -> Result<String, ComponentError> {
    let dir = base.system_root_directory.join("databases");
    let shown = dir.display();
    let unusable = |why: String| {
        ComponentError::Storage(format!(
            "the embedded databases directory {shown} is unusable: {why}"
        ))
    };
    tokio::fs::create_dir_all(&dir)
        .await
        .map_err(|e| unusable(e.to_string()))?;
    let meta = tokio::fs::metadata(&dir)
        .await
        .map_err(|e| unusable(e.to_string()))?;
    if !meta.is_dir() {
        return Err(unusable("not a directory".to_string()));
    }
    if meta.permissions().readonly() {
        return Err(unusable("read-only".to_string()));
    }
    Ok(format!("directory {shown}"))
}

/// Claim the store at `path` for deleting it: never while an engine has it
/// open. A store whose engine was just closed (evicted) is waited for while
/// its in-flight operations finish (bounded,
/// [`cognee_utils::store_claim::RELEASE_WAIT`]); a live engine, here or in
/// another process, refuses the delete with `StoreInUse` and nothing is
/// removed. The store itself is never opened.
async fn claim_for_delete(
    path: &Path,
    store: &'static str,
) -> Result<cognee_utils::StoreClaim, ComponentError> {
    Ok(cognee_utils::StoreClaim::acquire_async(path, store).await?)
}

/// Remove the lock file of a store just deleted under `claim`.
fn remove_lock_file(claim: &cognee_utils::StoreClaim) -> Result<(), ComponentError> {
    claim.remove_lock_file().map_err(ComponentError::from)
}

async fn remove_path(path: &Path) -> Result<(), ComponentError> {
    match tokio::fs::metadata(path).await {
        Ok(meta) if meta.is_dir() => tokio::fs::remove_dir_all(path).await?,
        Ok(_) => tokio::fs::remove_file(path).await?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

/// The embedded graph per dataset: one ladybug/kuzu database file per dataset
/// under its owner's databases directory.
pub struct LadybugDatasetHandler {
    name: &'static str,
}

impl LadybugDatasetHandler {
    /// Registered as `ladybug` and as `kuzu` (Python registers both names for
    /// the one handler).
    pub fn new(name: &'static str) -> Self {
        Self { name }
    }
}

#[async_trait]
impl DatasetDatabaseHandler for LadybugDatasetHandler {
    fn name(&self) -> &str {
        self.name
    }

    fn kind(&self) -> HandlerKind {
        HandlerKind::Graph
    }

    fn providers(&self) -> &[&'static str] {
        &["ladybug", "kuzu"]
    }

    async fn create_dataset(
        &self,
        base: &BackendBuildContext,
        dataset_id: Uuid,
        _owner_id: Uuid,
    ) -> Result<HandlerRecord, ComponentError> {
        let extension = if base.graph_provider == "kuzu" {
            "pkl"
        } else {
            "lbug"
        };
        Ok(HandlerRecord {
            provider: base.graph_provider.clone(),
            database_name: format!("{dataset_id}.{extension}"),
            ..HandlerRecord::default()
        })
    }

    fn dataset_context(
        &self,
        base: &BackendBuildContext,
        record: &HandlerRecord,
        owner_id: Uuid,
    ) -> Result<BackendBuildContext, ComponentError> {
        let mut ctx = base.clone();
        ctx.graph_provider = record.provider.clone();
        ctx.graph_file_path = owner_databases_dir(base, owner_id)
            .join(&record.database_name)
            .to_string_lossy()
            .into_owned();
        Ok(ctx)
    }

    /// Removes the database file and every sidecar lbug writes next to it
    /// ([`cognee_graph::LADYBUG_SIDECAR_SUFFIXES`]), plus the `.lock` Python
    /// removes too. Dataset ids are deterministic, so a same-name recreate
    /// puts its new store at the same path, and lbug 0.23 refuses to open a
    /// store next to a `.wal` another database wrote. The sidecars go first:
    /// if one cannot be removed, the store is still there for a retry.
    ///
    /// All of it under the store's claim, taken first: an engine that still
    /// has the store open (in this process or another) refuses the delete,
    /// and the store's `.cognee-lock` goes last, with the store.
    async fn delete_dataset(
        &self,
        base: &BackendBuildContext,
        record: &HandlerRecord,
        owner_id: Uuid,
    ) -> Result<(), ComponentError> {
        let path = owner_databases_dir(base, owner_id).join(&record.database_name);
        let claim = claim_for_delete(&path, "ladybug graph").await?;
        for suffix in cognee_graph::LADYBUG_SIDECAR_SUFFIXES
            .iter()
            .chain(std::iter::once(&".lock"))
        {
            let mut companion = path.clone().into_os_string();
            companion.push(suffix);
            remove_path(Path::new(&companion)).await?;
        }
        remove_path(&path).await?;
        remove_lock_file(&claim)
    }

    async fn probe(
        &self,
        base: &BackendBuildContext,
        _relational: &dyn RelationalDb,
    ) -> Result<String, ComponentError> {
        probe_databases_dir(base).await
    }
}

/// The embedded vector store per dataset: one LanceDB directory per dataset
/// under its owner's databases directory.
pub struct LanceDbDatasetHandler;

#[async_trait]
impl DatasetDatabaseHandler for LanceDbDatasetHandler {
    fn name(&self) -> &str {
        "lancedb"
    }

    fn kind(&self) -> HandlerKind {
        HandlerKind::Vector
    }

    fn providers(&self) -> &[&'static str] {
        &["lancedb"]
    }

    async fn create_dataset(
        &self,
        base: &BackendBuildContext,
        dataset_id: Uuid,
        owner_id: Uuid,
    ) -> Result<HandlerRecord, ComponentError> {
        let dir = owner_databases_dir(base, owner_id);
        tokio::fs::create_dir_all(&dir).await?;
        let name = format!("{dataset_id}.lance.db");
        Ok(HandlerRecord {
            provider: base.vector_provider.clone(),
            database_url: Some(dir.join(&name).to_string_lossy().into_owned()),
            database_name: name,
            ..HandlerRecord::default()
        })
    }

    fn dataset_context(
        &self,
        base: &BackendBuildContext,
        record: &HandlerRecord,
        owner_id: Uuid,
    ) -> Result<BackendBuildContext, ComponentError> {
        let mut ctx = base.clone();
        ctx.vector_provider = record.provider.clone();
        ctx.vector_db_url = match record.database_url.as_deref() {
            Some(url) if !url.is_empty() => url.to_string(),
            _ => owner_databases_dir(base, owner_id)
                .join(&record.database_name)
                .to_string_lossy()
                .into_owned(),
        };
        Ok(ctx)
    }

    async fn delete_dataset(
        &self,
        base: &BackendBuildContext,
        record: &HandlerRecord,
        owner_id: Uuid,
    ) -> Result<(), ComponentError> {
        let ctx = self.dataset_context(base, record, owner_id)?;
        // The same "is it local" test the adapter claims by: a store not on
        // this machine's disk has no claim (and no lock file) to take.
        let Some(path) = cognee_utils::store_claim::local_store_path(&ctx.vector_db_url) else {
            return remove_path(Path::new(&ctx.vector_db_url)).await;
        };
        // As the Ladybug handler: under the store's claim, lock file last.
        let claim = claim_for_delete(&path, "lancedb vector").await?;
        remove_path(&path).await?;
        remove_lock_file(&claim)
    }

    async fn probe(
        &self,
        base: &BackendBuildContext,
        _relational: &dyn RelationalDb,
    ) -> Result<String, ComponentError> {
        probe_databases_dir(base).await
    }
}

/// In-memory stores: each dataset's engine is a fresh one from the configured
/// in-memory factory, and nothing outlives the process. For tests and the
/// `mock` / `brute-force` providers.
pub struct MemoryDatasetHandler {
    kind: HandlerKind,
}

impl MemoryDatasetHandler {
    pub fn new(kind: HandlerKind) -> Self {
        Self { kind }
    }
}

#[async_trait]
impl DatasetDatabaseHandler for MemoryDatasetHandler {
    fn name(&self) -> &str {
        MEMORY_HANDLER
    }

    fn kind(&self) -> HandlerKind {
        self.kind
    }

    fn providers(&self) -> &[&'static str] {
        match self.kind {
            HandlerKind::Graph => &["mock"],
            HandlerKind::Vector => &["mock", "brute-force"],
        }
    }

    async fn create_dataset(
        &self,
        base: &BackendBuildContext,
        dataset_id: Uuid,
        _owner_id: Uuid,
    ) -> Result<HandlerRecord, ComponentError> {
        let provider = match self.kind {
            HandlerKind::Graph => base.graph_provider.clone(),
            HandlerKind::Vector => base.vector_provider.clone(),
        };
        Ok(HandlerRecord {
            provider,
            database_name: dataset_id.to_string(),
            ..HandlerRecord::default()
        })
    }

    fn dataset_context(
        &self,
        base: &BackendBuildContext,
        _record: &HandlerRecord,
        _owner_id: Uuid,
    ) -> Result<BackendBuildContext, ComponentError> {
        Ok(base.clone())
    }

    async fn delete_dataset(
        &self,
        _base: &BackendBuildContext,
        _record: &HandlerRecord,
        _owner_id: Uuid,
    ) -> Result<(), ComponentError> {
        Ok(())
    }

    async fn probe(
        &self,
        _base: &BackendBuildContext,
        _relational: &dyn RelationalDb,
    ) -> Result<String, ComponentError> {
        Ok("in-memory".to_string())
    }
}

#[cfg(all(test, feature = "ladybug"))]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code — panics are acceptable failures"
)]
mod tests {
    use cognee_graph::{GraphDBTrait, LADYBUG_SIDECAR_SUFFIXES, LadybugAdapter};

    use super::*;
    use crate::registry::tests::test_ctx;

    /// A `.wal` another database wrote: un-checkpointed writes of a store at
    /// another path.
    async fn foreign_wal(dir: &Path) -> Vec<u8> {
        let path = dir.join("other.lbug");
        let adapter = LadybugAdapter::new(path.to_str().unwrap()).await.unwrap();
        adapter.initialize().await.unwrap();
        let nodes: Vec<_> = (0..200)
            .map(|i| serde_json::json!({"id": format!("n{i}"), "name": "N", "type": "T"}))
            .collect();
        adapter.add_nodes_raw(nodes).await.unwrap();
        let wal = std::fs::read(format!("{}.wal", path.display())).unwrap();
        adapter.close().await.unwrap();
        wal
    }

    /// `delete_dataset` removes the store and every sidecar lbug writes next
    /// to it, so a same-name recreate (dataset ids are deterministic) starts
    /// clean instead of next to a stale `.wal` lbug 0.23 refuses.
    #[tokio::test]
    async fn delete_dataset_removes_every_ladybug_sidecar_and_a_recreate_starts_clean() {
        let root = tempfile::tempdir().unwrap();
        let mut base = test_ctx();
        base.system_root_directory = root.path().join("system");
        base.graph_provider = "ladybug".to_string();
        let handler = LadybugDatasetHandler::new("ladybug");
        let (owner, dataset) = (Uuid::new_v4(), Uuid::new_v4());
        let owner_dir = owner_databases_dir(&base, owner);
        std::fs::create_dir_all(&owner_dir).unwrap();

        let record = handler.create_dataset(&base, dataset, owner).await.unwrap();
        let path = handler
            .dataset_context(&base, &record, owner)
            .unwrap()
            .graph_file_path;
        let store = LadybugAdapter::new(&path).await.unwrap();
        store.initialize().await.unwrap();
        store.close().await.unwrap();
        // What a crashed engine (or an older build) can leave: every sidecar,
        // the `.wal` one another database wrote, and Python's `.lock`.
        let wal = foreign_wal(root.path()).await;
        for suffix in LADYBUG_SIDECAR_SUFFIXES.iter().chain([&".lock"]) {
            let contents: &[u8] = if *suffix == ".wal" { &wal } else { b"stale" };
            std::fs::write(format!("{path}{suffix}"), contents).unwrap();
        }
        let neighbour = owner_dir.join(format!("{}.lbug.wal", Uuid::new_v4()));
        std::fs::write(&neighbour, b"another dataset's").unwrap();
        let Err(wedged) = LadybugAdapter::new(&path).await else {
            panic!("lbug must refuse the stale .wal");
        };
        assert!(wedged.to_string().contains("does not match"), "{wedged}");

        handler.delete_dataset(&base, &record, owner).await.unwrap();
        let left: Vec<_> = std::fs::read_dir(&owner_dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        assert_eq!(
            left,
            std::slice::from_ref(&neighbour),
            "only another dataset's file stays"
        );

        // The same name again: a fresh, empty store opens.
        let again = handler.create_dataset(&base, dataset, owner).await.unwrap();
        assert_eq!(again.database_name, record.database_name);
        let fresh = LadybugAdapter::new(&path).await.unwrap();
        fresh.initialize().await.unwrap();
        let (nodes, _edges) = fresh.get_graph_data().await.unwrap();
        assert!(nodes.is_empty());
        fresh.close().await.unwrap();
    }

    /// The delete never removes a store an engine still has open: it is
    /// refused STORE_IN_USE with every file in place. Once the engine is
    /// closed, the delete removes the store and its `.cognee-lock`.
    #[tokio::test]
    async fn a_delete_waits_for_no_open_engine_and_removes_the_lock_file() {
        let root = tempfile::tempdir().unwrap();
        let mut base = test_ctx();
        base.system_root_directory = root.path().join("system");
        let handler = LadybugDatasetHandler::new("ladybug");
        let (owner, dataset) = (Uuid::new_v4(), Uuid::new_v4());
        let owner_dir = owner_databases_dir(&base, owner);
        std::fs::create_dir_all(&owner_dir).unwrap();
        let record = handler.create_dataset(&base, dataset, owner).await.unwrap();
        let path = handler
            .dataset_context(&base, &record, owner)
            .unwrap()
            .graph_file_path;
        let store = LadybugAdapter::new(&path).await.unwrap();
        store.initialize().await.unwrap();
        let lock_file = cognee_utils::store_claim::lock_file_path(Path::new(&path));
        assert!(lock_file.exists());

        let Err(ComponentError::StoreInUse(in_use)) =
            handler.delete_dataset(&base, &record, owner).await
        else {
            panic!("a store an engine has open must not be deleted");
        };
        assert_eq!(
            in_use.reason(),
            cognee_utils::InUseReason::OpenInThisProcess
        );
        assert!(Path::new(&path).exists(), "the open store was left alone");
        store.is_empty().await.expect("and it still serves");

        store.close().await.unwrap();
        drop(store);
        handler.delete_dataset(&base, &record, owner).await.unwrap();
        assert!(!Path::new(&path).exists());
        assert!(!lock_file.exists(), "the lock file goes with the store");
        assert_eq!(std::fs::read_dir(&owner_dir).unwrap().count(), 0);
    }

    /// A sidecar that cannot be removed fails the delete before the store
    /// goes, so the dataset can be deleted again once the cause is fixed.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_failed_sidecar_removal_keeps_the_store_for_a_retry() {
        let root = tempfile::tempdir().unwrap();
        let mut base = test_ctx();
        base.system_root_directory = root.path().join("system");
        let handler = LadybugDatasetHandler::new("ladybug");
        let (owner, dataset) = (Uuid::new_v4(), Uuid::new_v4());
        std::fs::create_dir_all(owner_databases_dir(&base, owner)).unwrap();
        let record = handler.create_dataset(&base, dataset, owner).await.unwrap();
        let path = handler
            .dataset_context(&base, &record, owner)
            .unwrap()
            .graph_file_path;
        std::fs::write(&path, b"store").unwrap();
        // A symlink to itself where `.wal` should be: inspecting it fails
        // with ELOOP, for root too.
        let wal = PathBuf::from(format!("{path}.wal"));
        std::os::unix::fs::symlink(&wal, &wal).unwrap();
        let result = handler.delete_dataset(&base, &record, owner).await;
        assert!(result.is_err(), "the looping .wal cannot be removed");
        assert!(Path::new(&path).exists(), "the store stays for a retry");

        // Fix the cause and delete again.
        std::fs::remove_file(&wal).unwrap();
        handler.delete_dataset(&base, &record, owner).await.unwrap();
        assert!(!Path::new(&path).exists());
        assert!(std::fs::symlink_metadata(&wal).is_err());
    }
}
