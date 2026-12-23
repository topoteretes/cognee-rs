//! Cascading deletion of data and datasets across all Cognee backends.
//!
//! Removes content in dependency order — relational DB → graph DB → vector DB →
//! file storage — so no orphaned references remain. Supports dry-run previews.
//!
//! Main types: [`DeleteService`] and [`AuthorizedDeleteService`] (the
//! permission-checked wrapper), plus [`RunSweeper`] — the same artifact
//! deletion path selected by *pipeline run* rather than by dataset, which is
//! how a failed cognify run is rolled back — and
//! [`recover_stale_pipeline_runs`], which applies that same rollback at
//! startup to the runs a killed process never got to fail (Python's
//! `cognee/modules/cognify/recovery.py`).

mod authorized;
mod code_repo_cleanup;
pub mod code_repo_rebuild;
mod edge_type_points;
mod startup_recovery;
mod sweep;

pub use authorized::AuthorizedDeleteService;
pub use startup_recovery::{
    ABANDONED_RUN_ERROR, DEFAULT_STALE_RUN_MIN_AGE, RecoveryReport, recover_stale_pipeline_runs,
};
pub use sweep::{RunSweeper, SweepOutcome, SweepScope, holding_run_id};

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use cognee_core::dataset_locks::DatasetLocks;
use cognee_database::{
    ClaimantScope, DatasetStorageLifecycle, DeleteDb, GraphEdge, GraphNode, PipelineRunRepository,
    PipelineRunStatus,
};
use cognee_graph::GraphDBTrait;
use cognee_models::dataset_scope::with_dataset;
use cognee_models::{Dataset, EdgeType, Triplet};
use cognee_session::SessionStore;
use cognee_storage::{StorageError, StorageTrait, removing_stored_files};
use cognee_vector::VectorDB;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tracing::{info, warn};
use uuid::Uuid;

impl DeleteScope {
    /// Whether this removes a single data item (`Data` / `DataInDataset`).
    pub fn is_data_item(&self) -> bool {
        matches!(
            self,
            DeleteScope::Data { .. } | DeleteScope::DataInDataset { .. }
        )
    }
}

/// The resolved item id of a single-item delete ([`DeleteResult::data_id`]).
fn resolved_data_id(request: &DeleteRequest, targets: &ResolvedDeleteTargets) -> Option<Uuid> {
    if request.scope.is_data_item() {
        targets.candidate_data_ids.first().copied()
    } else {
        None
    }
}

/// Invalidate the CODE search's parsed code-graph snapshots a delete of
/// `scope` may have made stale: the one dataset a by-id scope names (and the
/// unscoped snapshots), else every snapshot, since a by-name or store-wide
/// scope may reach any dataset.
///
/// A deliberate divergence from Python, which invalidates on delete only when
/// a code repository is deleted from a dataset that survives
/// (`cluster.mark_dataset_code_repos_for_rebuild`) and otherwise serves the
/// pre-delete snapshot until its entry expires (60 seconds by default).
fn invalidate_code_snapshots(scope: &DeleteScope) {
    match scope {
        DeleteScope::DataInDataset { dataset_id, .. } | DeleteScope::DatasetById { dataset_id } => {
            cognee_code_graph::query::invalidate_code_graph_snapshots(Some(*dataset_id));
        }
        _ => cognee_code_graph::query::clear_code_graph_snapshot_cache(),
    }
}

/// Map a `DeleteScope` variant to a human-readable label matching Python's
/// `COGNEE_FORGET_TARGET` values.
fn scope_label(scope: &DeleteScope) -> &'static str {
    match scope {
        DeleteScope::Data { .. } | DeleteScope::DataInDataset { .. } => "data_item",
        DeleteScope::Dataset { .. } | DeleteScope::DatasetById { .. } => "dataset",
        DeleteScope::User { .. } => "user",
        DeleteScope::All => "everything",
    }
}

/// Map a `DeleteMode` variant to a human-readable label.
fn mode_label(mode: &DeleteMode) -> &'static str {
    match mode {
        DeleteMode::Soft => "soft",
        DeleteMode::Hard => "hard",
    }
}

/// The legacy `Triplet_text` collection, as `(data_type, field_name)`.
/// Cognify no longer writes it (SDK-1115); delete still clears it.
const TRIPLET_DATA_TYPE: &str = "Triplet";
const TRIPLET_FIELD: &str = "text";

/// The `EdgeType_relationship_name` collection, as `(data_type, field_name)`.
const EDGE_TYPE_DATA_TYPE: &str = "EdgeType";
const EDGE_TYPE_FIELD: &str = "relationship_name";

/// Fallback vector collections used when `list_collections()` returns an empty
/// list (e.g. backends that do not implement dynamic discovery). The store-wide
/// wipe adds every collection the ownership ledger names to these, which is
/// what reaches a runtime graph schema's `{Model}_{field}` collections.
const FALLBACK_VECTOR_COLLECTIONS: &[(&str, &str)] = &[
    ("DocumentChunk", "text"),
    (cognee_models::DLT_ROW_TYPE, "text"),
    ("DltColumn", "properties"),
    ("SchemaTable", "name"),
    ("SchemaTable", "description"),
    ("SchemaRelationship", "name"),
    ("SchemaRelationship", "description"),
    ("Entity", "name"),
    ("EntityType", "name"),
    ("TextSummary", "text"),
    ("EdgeType", "relationship_name"),
    (TRIPLET_DATA_TYPE, TRIPLET_FIELD),
    // Legacy: written only by the removed `temporal_cognify` event pipeline
    // (SDK-1039). Kept so a wipe still clears what older builds wrote, as
    // `Triplet_text` is.
    ("Event", "name"),
];

/// What a delete removes.
///
/// `Data`, `Dataset` and `User` name their target through an **owner** in a
/// **tenant**: the dataset is resolved by `(name, owner, tenant_id)` with
/// strict tenant equality (`None` ⇔ a tenant-less row), data links are limited
/// to datasets that owner owns in that tenant, and `User` covers the owner's
/// datasets in that tenant only — Python's `get_dataset_ids` rule
/// (`cognee/modules/data/methods/get_dataset_ids.py:29-34@37f788bd2`). They are
/// the owner-scoped forms, right where ownership is the authorization (no ACL
/// wired); a name never reaches a dataset of another owner or tenant.
///
/// `DataInDataset` and `DatasetById` name the dataset **by id**, whoever owns
/// it — Python's `datasets.delete_data(dataset_id, data_id)` and
/// `datasets.empty_dataset(dataset_id)`
/// (`cognee/api/v1/datasets/datasets.py:184-215, 218-313` at f154b32), which
/// authorize with `get_authorized_dataset(user, dataset_id, "delete")`, i.e. a
/// `delete` grant, not ownership. `DeleteService` does **not** authorize them:
/// the caller checks `delete` on `dataset_id` first, or uses
/// [`AuthorizedDeleteService`], which does (SDK-936) — in the caller's tenant,
/// so a grant only in another tenant is denied like no grant
/// (`get_all_user_permission_datasets.py:49-53@37f788bd2`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum DeleteScope {
    Data {
        owner_id: Uuid,
        data_id: Uuid,
        dataset_name: Option<String>,
        /// When `true`, automatically delete the owning dataset if it becomes
        /// empty after this data item is removed. Mirrors Python's
        /// `delete_dataset_if_empty` parameter. Defaults to `false`.
        #[serde(default)]
        delete_dataset_if_empty: bool,
        /// The tenant `dataset_name` (or, without a name, the owner's linked
        /// datasets) resolves in — strict equality, `None` ⇔ tenant-less.
        #[serde(default)]
        tenant_id: Option<Uuid>,
    },
    Dataset {
        owner_id: Uuid,
        dataset_name: String,
        /// The tenant `dataset_name` resolves in — strict equality, `None` ⇔
        /// tenant-less.
        #[serde(default)]
        tenant_id: Option<Uuid>,
    },
    /// One data item of the dataset `dataset_id`, whoever owns either. The item
    /// must be attached to that dataset; only that link is detached.
    DataInDataset {
        dataset_id: Uuid,
        data_id: Uuid,
        /// Delete the dataset too when this was its last data item (Python's
        /// `delete_dataset_if_empty`).
        #[serde(default)]
        delete_dataset_if_empty: bool,
    },
    /// The dataset `dataset_id` and everything in it, whoever owns it.
    DatasetById { dataset_id: Uuid },
    /// Every dataset `owner_id` owns **in `tenant_id`** (strict equality),
    /// deleted one after another by id, stopping at the first failure — like
    /// Python's `forget(everything=True)` → `datasets.delete_all(user)`
    /// (`cognee/api/v1/forget/forget.py:191-205@37f788bd2`,
    /// `cognee/api/v1/datasets/datasets.py:316-323@37f788bd2`). Like Python
    /// it does **not** delete search history: the history table has no tenant
    /// or dataset column, so clearing it here would reach the owner's other
    /// tenants.
    User {
        owner_id: Uuid,
        /// The tenant whose datasets are deleted; `None` ⇔ tenant-less ones.
        #[serde(default)]
        tenant_id: Option<Uuid>,
    },
    /// The plain service's **store-wide** wipe (every dataset, the whole graph
    /// and vector store, all search history, the session cache).
    /// [`AuthorizedDeleteService`] instead expands it to the caller's
    /// `delete`-authorized datasets in its tenant.
    All,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum DeleteMode {
    Soft,
    Hard,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeleteRequest {
    pub scope: DeleteScope,
    pub mode: DeleteMode,
    /// When true: delete graph + vector only; preserve relational rows and raw
    /// files; reset the pipeline stamps Python's `*_memory_only` forget
    /// targets reset (a dataset: every pipeline's; one item: its
    /// `indexing_pipeline` and `cognify_pipeline` stamps).
    #[serde(default)]
    pub memory_only: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct DeletePreview {
    pub datasets_to_delete: usize,
    pub dataset_links_to_delete: usize,
    pub data_to_delete: usize,
    pub storage_files_to_delete: usize,
    pub graph_nodes_to_delete: usize,
    /// The graph edges the delete would remove: the count
    /// [`DeleteResult::deleted_graph_edges`] reports, selected the same way.
    ///
    /// Unlike [`Self::graph_nodes_to_delete`] and
    /// [`Self::vector_points_to_delete`], this is also counted for a
    /// data-item scope (`Data`, `DataInDataset`): a data row belongs to one
    /// dataset, so the item's one cleanup is selected as the run selects it.
    /// Several datasets deleted together are counted one after the other, as
    /// the run cleans them up.
    #[serde(default)]
    pub graph_edges_to_delete: usize,
    pub vector_points_to_delete: usize,
    pub provenance_nodes_to_delete: usize,
    pub provenance_edges_to_delete: usize,
    pub search_queries_to_delete: usize,
    /// Always 0: the preview does not run the Hard-mode orphan sweep, whose
    /// freed `EdgeType` points [`DeleteResult::deleted_orphan_edge_types`]
    /// counts. Kept for API compatibility.
    pub orphaned_edge_types_to_delete: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct DeleteResult {
    pub deleted_datasets: usize,
    pub deleted_dataset_links: usize,
    pub deleted_data: usize,
    pub deleted_storage_files: usize,
    pub deleted_graph_nodes: usize,
    /// The graph edges the delete removed, as the ownership ledger knows them
    /// — Python's delete receipt `deleted_edges` (`DeleteDataReceiptDTO`, the
    /// edge triples `execute_source_ref_removal` hard-deletes).
    ///
    /// Counted as distinct graph edges `(source, target, relationship)` (the
    /// relationship being the row's `label`, else its `relationship_name`,
    /// the key `GraphDBTrait::delete_edge_triples` takes), over the ledger
    /// rows of the deleted scope whose edge leaves the graph:
    ///
    /// - the rows no surviving owner claims that have a deleted endpoint (the
    ///   edge cascades with the node);
    /// - the per-document rows no surviving owner claims whose endpoints both
    ///   survive (removed directly with `delete_edge_triples`, SDK-1694 O6);
    /// - the scope's other rows with a deleted endpoint (a dataset's shared
    ///   rows, a data item's legacy nil-`data_id` structural rows).
    ///
    /// A dataset dropped whole under per-dataset storage counts every distinct
    /// edge its rows name; the store-wide `All` counts what its preview
    /// counts. Edges the Hard-mode orphan sweeps cascade (with the degree-one
    /// entities they remove) are **not** counted here, as
    /// [`Self::deleted_graph_nodes`] does not count those nodes either
    /// ([`Self::deleted_orphan_entities`]). Without a graph database nothing
    /// is removed and 0 is reported, as for nodes.
    #[serde(default)]
    pub deleted_graph_edges: usize,
    pub deleted_vector_points: usize,
    pub deleted_provenance_nodes: usize,
    pub deleted_provenance_edges: usize,
    pub deleted_orphan_entities: usize,
    pub deleted_orphan_entity_types: usize,
    /// The `EdgeType_relationship_name` points the Hard-mode orphan sweep
    /// freed: those of the edges that went with the degree-one nodes it
    /// removed, once no surviving ledger row claims their text and no edge
    /// left in the graph maps to them (SDK-709). Like
    /// [`Self::deleted_orphan_entities`], not part of
    /// [`Self::deleted_vector_points`], which counts the `EdgeType` points the
    /// data and dataset cleanups free (the edges their rows name and those
    /// that cascade with the nodes they delete). 0 for a Soft delete.
    ///
    /// It used to count the `EdgeType` graph nodes a former Hard-mode sweep
    /// removed, which never existed: cognify only vector-indexes `EdgeType`s.
    pub deleted_orphan_edge_types: usize,
    pub deleted_pipeline_runs: usize,
    /// Data rows whose `pipeline_status` the delete changed: the rows of a
    /// deleted (or memory-only forgotten) dataset, the item of a memory-only
    /// item forget, and the surviving code repositories a data-item delete
    /// of a code repository marked for rebuild
    /// ([`code_repo_rebuild::mark_dataset_code_repos_for_rebuild`]), and on a
    /// shared graph store, for a data-item or dataset delete of a code
    /// repository, those of other datasets naming the same `repo_path`
    /// ([`code_repo_rebuild::datasets_naming_repo_paths`]). A plain data-item
    /// delete of any other row changes no other row's stamps.
    pub cleared_pipeline_statuses: usize,
    pub deleted_search_queries: usize,
    pub pruned_sessions: bool,
    pub warnings: Vec<String>,
    /// The canonical id of the item a single-item delete (`Data` /
    /// `DataInDataset`) acted on: the row id the requested id resolved to,
    /// which differs from the request when a pre-fork `legacy_id` was passed
    /// (Python's delete receipt reports the resolved `data_id`). `None` for
    /// every other scope.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data_id: Option<Uuid>,
}

#[derive(Debug, Error)]
pub enum DeleteError {
    #[error("{0}")]
    Validation(String),

    #[error("{0}")]
    Runtime(String),

    #[error("Graph cleanup failed: {0}")]
    GraphCleanup(String),

    #[error("Vector cleanup failed: {0}")]
    VectorCleanup(String),

    #[error("Permission denied: {0}")]
    PermissionDenied(String),

    /// A multi-dataset delete (e.g. `AuthorizedDeleteService`'s
    /// [`DeleteScope::All`]) stopped at the first failing dataset. Like
    /// Python's `datasets.delete_all`, which empties the datasets one by one
    /// and lets the first exception propagate
    /// (`cognee/api/v1/datasets/datasets.py:316-323@37f788bd2`), the datasets
    /// before it **stay deleted**; `completed` reports what they removed so
    /// the caller does not lose that work, and `source` is the failure.
    #[error(
        "delete stopped at dataset {failed_dataset_id} after deleting {} dataset(s): {source}",
        completed.deleted_datasets
    )]
    Partial {
        completed: Box<DeleteResult>,
        failed_dataset_id: Uuid,
        source: Box<DeleteError>,
    },
}

/// Field-wise sum, for aggregating per-dataset results. Destructures `rhs`
/// exhaustively so a new field cannot be silently dropped from the sum.
impl std::ops::AddAssign for DeleteResult {
    fn add_assign(&mut self, rhs: Self) {
        let DeleteResult {
            deleted_datasets,
            deleted_dataset_links,
            deleted_data,
            deleted_storage_files,
            deleted_graph_nodes,
            deleted_graph_edges,
            deleted_vector_points,
            deleted_provenance_nodes,
            deleted_provenance_edges,
            deleted_orphan_entities,
            deleted_orphan_entity_types,
            deleted_orphan_edge_types,
            deleted_pipeline_runs,
            cleared_pipeline_statuses,
            deleted_search_queries,
            pruned_sessions,
            warnings,
            data_id,
        } = rhs;
        self.deleted_datasets += deleted_datasets;
        self.deleted_dataset_links += deleted_dataset_links;
        self.deleted_data += deleted_data;
        self.deleted_storage_files += deleted_storage_files;
        self.deleted_graph_nodes += deleted_graph_nodes;
        self.deleted_graph_edges += deleted_graph_edges;
        self.deleted_vector_points += deleted_vector_points;
        self.deleted_provenance_nodes += deleted_provenance_nodes;
        self.deleted_provenance_edges += deleted_provenance_edges;
        self.deleted_orphan_entities += deleted_orphan_entities;
        self.deleted_orphan_entity_types += deleted_orphan_entity_types;
        self.deleted_orphan_edge_types += deleted_orphan_edge_types;
        self.deleted_pipeline_runs += deleted_pipeline_runs;
        self.cleared_pipeline_statuses += cleared_pipeline_statuses;
        self.deleted_search_queries += deleted_search_queries;
        self.pruned_sessions |= pruned_sessions;
        self.warnings.extend(warnings);
        self.data_id = self.data_id.or(data_id);
    }
}

/// Field-wise sum. Destructures `rhs` exhaustively so a new field cannot be
/// silently dropped. Note that summing per-dataset previews under-counts data
/// shared between those datasets; use [`DeleteService::preview_datasets_by_id`]
/// for a set of datasets deleted together.
impl std::ops::AddAssign for DeletePreview {
    fn add_assign(&mut self, rhs: Self) {
        let DeletePreview {
            datasets_to_delete,
            dataset_links_to_delete,
            data_to_delete,
            storage_files_to_delete,
            graph_nodes_to_delete,
            graph_edges_to_delete,
            vector_points_to_delete,
            provenance_nodes_to_delete,
            provenance_edges_to_delete,
            search_queries_to_delete,
            orphaned_edge_types_to_delete,
        } = rhs;
        self.datasets_to_delete += datasets_to_delete;
        self.dataset_links_to_delete += dataset_links_to_delete;
        self.data_to_delete += data_to_delete;
        self.storage_files_to_delete += storage_files_to_delete;
        self.graph_nodes_to_delete += graph_nodes_to_delete;
        self.graph_edges_to_delete += graph_edges_to_delete;
        self.vector_points_to_delete += vector_points_to_delete;
        self.provenance_nodes_to_delete += provenance_nodes_to_delete;
        self.provenance_edges_to_delete += provenance_edges_to_delete;
        self.search_queries_to_delete += search_queries_to_delete;
        self.orphaned_edge_types_to_delete += orphaned_edge_types_to_delete;
    }
}

/// The `pipeline_runs` name a delete records itself under (Python's `forget`
/// operation), on every dataset it touched.
pub const FORGET_PIPELINE_NAME: &str = "forget";

/// The change-record pipelines (`forget`, `improve`): rows that mark a write,
/// not a runnable pipeline.
pub use cognee_database::pipelines::CHANGE_RECORD_PIPELINE_NAMES;

struct ResolvedDeleteTargets {
    datasets_to_delete: Vec<Dataset>,
    links_to_detach: Vec<(Uuid, Uuid)>,
    candidate_data_ids: Vec<Uuid>,
}

/// What the graph/vector phase of a delete removed (or, previewed, would
/// remove) from the stores and the ownership ledger.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct ArtifactCounts {
    graph_nodes: usize,
    /// See [`DeleteResult::deleted_graph_edges`].
    graph_edges: usize,
    vector_points: usize,
    provenance_nodes: usize,
    provenance_edges: usize,
}

impl std::ops::AddAssign for ArtifactCounts {
    fn add_assign(&mut self, rhs: Self) {
        let ArtifactCounts {
            graph_nodes,
            graph_edges,
            vector_points,
            provenance_nodes,
            provenance_edges,
        } = rhs;
        self.graph_nodes += graph_nodes;
        self.graph_edges += graph_edges;
        self.vector_points += vector_points;
        self.provenance_nodes += provenance_nodes;
        self.provenance_edges += provenance_edges;
    }
}

pub struct DeleteService {
    storage: Arc<dyn StorageTrait>,
    database: Arc<dyn DeleteDb>,
    graph_db: Option<Arc<dyn GraphDBTrait>>,
    vector_db: Option<Arc<dyn VectorDB>>,
    session_store: Option<Arc<dyn SessionStore>>,
    pipeline_run_repo: Option<Arc<dyn PipelineRunRepository>>,
    dataset_locks: Option<Arc<DatasetLocks>>,
    /// Per-dataset storage (`ENABLE_BACKEND_ACCESS_CONTROL`), when on.
    dataset_storage: Option<Arc<dyn DatasetStorageLifecycle>>,
}

impl DeleteService {
    pub fn new(storage: Arc<dyn StorageTrait>, database: Arc<dyn DeleteDb>) -> Self {
        Self {
            storage,
            database,
            graph_db: None,
            vector_db: None,
            session_store: None,
            pipeline_run_repo: None,
            // Python's forget takes the process's one dataset lock registry;
            // `with_dataset_locks` swaps in a host's own.
            dataset_locks: Some(DatasetLocks::global()),
            dataset_storage: None,
        }
    }

    /// Run under per-dataset storage (`ENABLE_BACKEND_ACCESS_CONTROL`): every
    /// dataset has its own graph and vector databases, which the wired
    /// `graph_db` / `vector_db` reach through the dataset scope
    /// (`docs/design/per-dataset-storage.md`).
    ///
    /// - Deleting a dataset — or its memory only — drops its databases
    ///   (Python `delete_dataset`'s handler calls), instead of deleting its
    ///   artifacts one by one from a shared store. The ledger still sizes
    ///   the report.
    /// - Deleting a data item removes its artifacts inside its dataset's own
    ///   databases.
    /// - The store-wide `All` drops every dataset's databases.
    /// - Hard mode's orphan sweeps run in each affected dataset.
    pub fn with_dataset_storage(mut self, storage: Arc<dyn DatasetStorageLifecycle>) -> Self {
        self.dataset_storage = Some(storage);
        self
    }

    /// Which ownership rows protect an artifact from a data-scoped delete.
    ///
    /// One shared store (the default) holds every dataset's graph, and entity
    /// ids carry no dataset, so a row of *any* other dataset names the same
    /// physical node and must protect it (SDK-948). Under per-dataset storage
    /// each dataset has its own databases, so only rows of the same dataset
    /// do. Python makes the same switch on `backend_access_control_enabled()`.
    fn claimant_scope(&self) -> ClaimantScope {
        if self.dataset_storage.is_some() {
            ClaimantScope::SameDataset
        } else {
            ClaimantScope::AnyDataset
        }
    }

    /// Take the per-dataset lock of every dataset a delete touches, from the
    /// shared registry `locks` — the one the embedder's pipelines and creates
    /// use (`AddPipeline::with_dataset_locks`), so a delete waits for them and
    /// they wait for it, as Python's `dataset_lock` does for every delete
    /// (`cognee/api/v1/datasets/datasets.py:198, 244`,
    /// `cognee/api/v1/forget/forget.py:298, 399@37f788bd2`).
    ///
    /// Locked, by dataset row id: `DatasetById`, `DataInDataset`, `Dataset`
    /// (the id its name resolves to), `Data` (its named dataset, or every
    /// dataset of the owner in the tenant the item is linked to), and each
    /// dataset of `User` / [`Self::execute_datasets_by_id`] in turn. The
    /// plain store-wide `All` and every `preview*` take no lock. Targets are
    /// resolved again under the lock, so the delete never acts on what it saw
    /// before waiting.
    ///
    /// Re-entrant through [`DatasetLocks::hold`]: a caller that already holds
    /// a dataset that way (an operation that deletes then re-adds) does not
    /// wait on itself. A caller holding a plain [`DatasetLocks::lock`] guard on
    /// the same dataset **would** — use `hold` for that. Without this hook
    /// nothing is locked (the default).
    pub fn with_dataset_locks(mut self, locks: Arc<DatasetLocks>) -> Self {
        self.dataset_locks = Some(locks);
        self
    }

    pub fn with_graph_db(mut self, graph_db: Arc<dyn GraphDBTrait>) -> Self {
        self.graph_db = Some(graph_db);
        self
    }

    pub fn with_vector_db(mut self, vector_db: Arc<dyn VectorDB>) -> Self {
        self.vector_db = Some(vector_db);
        self
    }

    pub fn with_session_store(mut self, store: Arc<dyn SessionStore>) -> Self {
        self.session_store = Some(store);
        self
    }

    /// Wire a [`PipelineRunRepository`] so a delete records its `forget`
    /// change row (see `record_forget`). Unset, no row is written.
    pub fn with_pipeline_run_repo(mut self, repo: Arc<dyn PipelineRunRepository>) -> Self {
        self.pipeline_run_repo = Some(repo);
        self
    }

    #[tracing::instrument(
        name = "cognee.delete.preview",
        skip(self, request),
        fields(
            cognee.forget.target = %scope_label(&request.scope),
            cognee.result.count = tracing::field::Empty,
        )
    )]
    pub async fn preview(&self, request: &DeleteRequest) -> Result<DeletePreview, DeleteError> {
        if let DeleteScope::User {
            owner_id,
            tenant_id,
        } = &request.scope
        {
            let ids = self
                .owner_dataset_ids_in_tenant(*owner_id, *tenant_id)
                .await?;
            return self.preview_datasets_by_id(&ids).await;
        }
        self.preview_resolved(request).await
    }

    /// [`Self::preview`] for every scope but `User` (expanded per dataset
    /// before it gets here).
    async fn preview_resolved(
        &self,
        request: &DeleteRequest,
    ) -> Result<DeletePreview, DeleteError> {
        let targets = self.resolve_targets(request).await?;
        let search_queries_to_delete = match &request.scope {
            // Expanded by `preview` per dataset; never counts history.
            DeleteScope::User { .. } => 0,
            DeleteScope::All => self
                .database
                .count_all_search_history()
                .await
                .map_err(|e| {
                    DeleteError::Runtime(format!("Failed to count all search history: {e}"))
                })? as usize,
            DeleteScope::Data { .. }
            | DeleteScope::Dataset { .. }
            | DeleteScope::DataInDataset { .. }
            | DeleteScope::DatasetById { .. } => 0,
        };
        self.preview_targets(
            targets,
            search_queries_to_delete,
            request.scope.is_data_item(),
        )
        .await
    }

    /// Preview deleting the datasets `dataset_ids` **together**, by id,
    /// whoever owns them (no authorization — see
    /// [`AuthorizedDeleteService`]). The targets are resolved over the union,
    /// so a data item linked only to datasets in the set counts as deleted
    /// once — which is what deleting them one after another does, and what a
    /// sum of per-dataset previews would miss (each would see the other link
    /// and count it 0).
    #[tracing::instrument(name = "cognee.delete.preview_datasets_by_id", skip_all)]
    pub async fn preview_datasets_by_id(
        &self,
        dataset_ids: &[Uuid],
    ) -> Result<DeletePreview, DeleteError> {
        let mut datasets = Vec::with_capacity(dataset_ids.len());
        for id in dataset_ids {
            datasets.push(self.dataset_by_id(*id).await?);
        }
        let targets = self.resolve_dataset_list(datasets).await?;
        self.preview_targets(targets, 0, false).await
    }

    /// The ids of the datasets `owner_id` owns in `tenant_id` (strict
    /// equality, `None` ⇔ tenant-less), in listing order — the `User` scope's
    /// target set (`get_dataset_ids.py:29-34@37f788bd2`).
    pub(crate) async fn owner_dataset_ids_in_tenant(
        &self,
        owner_id: Uuid,
        tenant_id: Option<Uuid>,
    ) -> Result<Vec<Uuid>, DeleteError> {
        Ok(self
            .database
            .list_datasets_by_owner(owner_id)
            .await
            .map_err(|error| {
                DeleteError::Runtime(format!(
                    "Failed to list datasets for owner {owner_id}: {error}"
                ))
            })?
            .into_iter()
            .filter(|ds| ds.tenant_id == tenant_id)
            .map(|ds| ds.id)
            .collect())
    }

    /// Delete the datasets `dataset_ids`, one after another, each **by id**
    /// (`DeleteScope::DatasetById`, whoever owns it — no authorization here,
    /// see [`AuthorizedDeleteService`]). Stops at the first failure like
    /// Python's `datasets.delete_all`
    /// (`cognee/api/v1/datasets/datasets.py:316-323@37f788bd2`): a failure
    /// before any dataset was deleted is returned as is; a later one returns
    /// [`DeleteError::Partial`] with the sum of the completed results (the
    /// datasets before it stay deleted).
    ///
    /// Each dataset's row is re-read first — under its lock when
    /// [`Self::with_dataset_locks`] is wired — and a dataset that no longer
    /// exists (deleted concurrently between the caller's listing and here) is
    /// **skipped**, not a failure: what the delete was for already happened.
    /// Python would raise for it (`get_authorized_dataset` finds no such
    /// dataset); this is a deliberate divergence, since a concurrent delete is
    /// exactly what the lock makes the loop wait for. Any other error still
    /// stops the loop.
    #[tracing::instrument(name = "cognee.delete.execute_datasets_by_id", skip_all)]
    pub async fn execute_datasets_by_id(
        &self,
        dataset_ids: &[Uuid],
        mode: DeleteMode,
        memory_only: bool,
    ) -> Result<DeleteResult, DeleteError> {
        let mut total = DeleteResult::default();
        let mut completed = 0usize;
        for dataset_id in dataset_ids {
            let attempt = self.delete_dataset_if_present(*dataset_id, mode.clone(), memory_only);
            let outcome = match &self.dataset_locks {
                Some(locks) => locks.hold([*dataset_id], attempt).await,
                None => attempt.await,
            };
            match outcome {
                Ok(Some(result)) => {
                    total += result;
                    completed += 1;
                }
                Ok(None) => {
                    info!(
                        dataset_id = %dataset_id,
                        "dataset no longer exists; skipped by the per-dataset delete"
                    );
                }
                Err(error) if completed == 0 => return Err(error),
                Err(error) => {
                    tracing::warn!(
                        failed_dataset = %dataset_id,
                        completed_datasets = completed,
                        "per-dataset delete stopped at the first failing dataset"
                    );
                    return Err(DeleteError::Partial {
                        completed: Box::new(total),
                        failed_dataset_id: *dataset_id,
                        source: Box::new(error),
                    });
                }
            }
        }
        Ok(total)
    }

    /// One step of [`Self::execute_datasets_by_id`]: `None` when the dataset
    /// row is gone, else the by-id delete's result.
    async fn delete_dataset_if_present(
        &self,
        dataset_id: Uuid,
        mode: DeleteMode,
        memory_only: bool,
    ) -> Result<Option<DeleteResult>, DeleteError> {
        let exists = self
            .database
            .get_dataset_by_id(dataset_id)
            .await
            .map_err(|error| {
                DeleteError::Runtime(format!("Failed to resolve dataset {dataset_id}: {error}"))
            })?
            .is_some();
        if !exists {
            return Ok(None);
        }
        let request = DeleteRequest {
            scope: DeleteScope::DatasetById { dataset_id },
            mode,
            memory_only,
        };
        self.execute_resolved(&request).await.map(Some)
    }

    /// The datasets whose locks a delete of `scope` takes (see
    /// [`Self::with_dataset_locks`]). A name that resolves to nothing yields
    /// no key; the delete then reports the missing dataset as usual.
    async fn lock_keys(&self, scope: &DeleteScope) -> Result<Vec<Uuid>, DeleteError> {
        let by_name = |owner_id: Uuid, name: String, tenant_id: Option<Uuid>| async move {
            self.database
                .get_dataset_by_name_in_tenant(&name, owner_id, tenant_id)
                .await
                .map(|found| found.map(|ds| ds.id).into_iter().collect::<Vec<_>>())
                .map_err(|error| {
                    DeleteError::Runtime(format!("Failed to resolve dataset '{name}': {error}"))
                })
        };
        match scope {
            DeleteScope::DatasetById { dataset_id }
            | DeleteScope::DataInDataset { dataset_id, .. } => Ok(vec![*dataset_id]),
            DeleteScope::Dataset {
                owner_id,
                dataset_name,
                tenant_id,
            }
            | DeleteScope::Data {
                owner_id,
                dataset_name: Some(dataset_name),
                tenant_id,
                ..
            } => by_name(*owner_id, dataset_name.clone(), *tenant_id).await,
            DeleteScope::Data {
                owner_id,
                data_id,
                dataset_name: None,
                tenant_id,
                ..
            } => Ok(self
                .database
                .list_datasets_for_data(*data_id)
                .await
                .map_err(|error| {
                    DeleteError::Runtime(format!(
                        "Failed to list datasets for data {data_id}: {error}"
                    ))
                })?
                .into_iter()
                .filter(|ds| ds.owner_id == *owner_id && ds.tenant_id == *tenant_id)
                .map(|ds| ds.id)
                .collect()),
            // `User` is locked per dataset by `execute_datasets_by_id`; the
            // store-wide `All` is not dataset-scoped.
            DeleteScope::User { .. } | DeleteScope::All => Ok(Vec::new()),
        }
    }

    /// `data_item_scope`: the request is a data-item delete
    /// ([`DeleteScope::is_data_item`]), whose run also cleans up each
    /// deletable item's artifacts (see [`Self::count_data_item_graph_edges`]).
    async fn preview_targets(
        &self,
        targets: ResolvedDeleteTargets,
        search_queries_to_delete: usize,
        data_item_scope: bool,
    ) -> Result<DeletePreview, DeleteError> {
        let data_to_delete = self
            .count_data_that_would_be_deleted(&targets.candidate_data_ids, &targets.links_to_detach)
            .await?;

        // Count graph nodes, vector points, and provenance rows from tables
        let counts = self.count_graph_vector_artifacts(&targets).await?;
        let graph_edges = if data_item_scope {
            counts.graph_edges + self.count_data_item_graph_edges(&targets).await?
        } else {
            counts.graph_edges
        };

        tracing::Span::current().record("cognee.result.count", data_to_delete);

        info!(
            datasets = targets.datasets_to_delete.len(),
            links = targets.links_to_detach.len(),
            data = data_to_delete,
            graph_nodes = counts.graph_nodes,
            graph_edges,
            vector_points = counts.vector_points,
            "delete preview computed"
        );

        Ok(DeletePreview {
            datasets_to_delete: targets.datasets_to_delete.len(),
            dataset_links_to_delete: targets.links_to_detach.len(),
            data_to_delete,
            storage_files_to_delete: data_to_delete,
            graph_nodes_to_delete: counts.graph_nodes,
            graph_edges_to_delete: graph_edges,
            vector_points_to_delete: counts.vector_points,
            provenance_nodes_to_delete: counts.provenance_nodes,
            provenance_edges_to_delete: counts.provenance_edges,
            search_queries_to_delete,
            // No delete sweeps orphaned `EdgeType`s on their own (SDK-709):
            // the `EdgeType` points a delete frees are counted in
            // `vector_points_to_delete`, so this stays 0.
            orphaned_edge_types_to_delete: 0,
        })
    }

    #[tracing::instrument(
        name = "cognee.delete.execute",
        skip(self, request),
        fields(
            cognee.forget.target = %scope_label(&request.scope),
            cognee.operation.mode = %mode_label(&request.mode),
            cognee.result.count = tracing::field::Empty,
        )
    )]
    pub async fn execute(&self, request: &DeleteRequest) -> Result<DeleteResult, DeleteError> {
        if let DeleteScope::User {
            owner_id,
            tenant_id,
        } = &request.scope
        {
            let ids = self
                .owner_dataset_ids_in_tenant(*owner_id, *tenant_id)
                .await?;
            return self
                .execute_datasets_by_id(&ids, request.mode.clone(), request.memory_only)
                .await;
        }
        match &self.dataset_locks {
            Some(locks) => {
                let keys = self.lock_keys(&request.scope).await?;
                locks.hold(keys, self.execute_resolved(request)).await
            }
            None => self.execute_resolved(request).await,
        }
    }

    /// [`Self::execute`] for every scope but `User` (expanded per dataset
    /// before it gets here). Never calls [`Self::execute`], so the per-dataset
    /// loops built on it do not recurse.
    ///
    /// Whatever the outcome, the CODE search's parsed code-graph snapshots of
    /// the affected datasets are invalidated afterwards
    /// ([`invalidate_code_snapshots`]), since a delete that failed part way
    /// may still have changed the graph.
    async fn execute_resolved(&self, request: &DeleteRequest) -> Result<DeleteResult, DeleteError> {
        let outcome = self.execute_resolved_inner(request).await;
        invalidate_code_snapshots(&request.scope);
        outcome
    }

    async fn execute_resolved_inner(
        &self,
        request: &DeleteRequest,
    ) -> Result<DeleteResult, DeleteError> {
        let targets = self.resolve_targets(request).await?;

        info!(
            datasets = targets.datasets_to_delete.len(),
            links = targets.links_to_detach.len(),
            data_candidates = targets.candidate_data_ids.len(),
            "delete targets resolved"
        );

        let mut warnings = Vec::new();
        let mut deleted_links = 0usize;
        let mut deleted_datasets = 0usize;
        let mut deleted_data = 0usize;
        let mut deleted_storage = 0usize;
        let mut deleted_pipeline_runs = 0usize;
        let mut cleared_pipeline_statuses = 0usize;

        // ------------------------------------------------------------------
        // Memory-only path: wipe graph+vector, reset the pipeline stamps,
        // preserve relational rows and files.
        // ------------------------------------------------------------------
        if request.memory_only {
            return self.execute_memory_only(request, &targets).await;
        }

        // ------------------------------------------------------------------
        // Phase 0: Pipeline status cleanup (while rows are still attached)
        // ------------------------------------------------------------------
        // Clear pipeline_status JSON entries for datasets about to be deleted.
        // This must run before the rows are detached (`data.dataset_id`
        // cleared), since that column is how the dataset's Data records are
        // found.

        for dataset in &targets.datasets_to_delete {
            let count = self
                .database
                .clear_pipeline_status_for_dataset(dataset.id)
                .await
                .map_err(|error| {
                    DeleteError::Runtime(format!(
                        "Failed to clear pipeline_status for dataset '{}': {error}",
                        dataset.name
                    ))
                })?;
            cleared_pipeline_statuses += count;

            // No `INITIATED` reset row: Python's forget stopped writing one in
            // `dc0b4ad6a`. Per-item completion markers, cleared above, are
            // what lets a re-add be cognified again.
        }

        // A data-item delete clears no other row's stamps: the deleted row
        // goes with its own, and only a deleted code repository's surviving
        // siblings are marked for rebuild (after phase 2, below). Python's
        // `datasets.delete_data` touches no other row either.

        // ------------------------------------------------------------------
        // Phase 1: Graph/vector cleanup (before relational provenance is gone)
        // ------------------------------------------------------------------

        let (artifacts, gv_warnings) = self.cleanup_graph_vector(request, &targets).await?;
        warnings.extend(gv_warnings);
        let ArtifactCounts {
            graph_nodes: deleted_graph_nodes,
            graph_edges: deleted_graph_edges,
            vector_points: deleted_vector_points,
            provenance_nodes: deleted_provenance_nodes,
            provenance_edges: deleted_provenance_edges,
        } = artifacts;

        info!(
            deleted_graph_nodes,
            deleted_graph_edges,
            deleted_vector_points,
            deleted_provenance_nodes,
            deleted_provenance_edges,
            "phase 1: graph/vector cleanup completed"
        );

        // ------------------------------------------------------------------
        // Phase 2: Relational cleanup (links, datasets, data, storage)
        // ------------------------------------------------------------------

        // The code-repository rows among the detached pairs, read while they
        // still exist; their working copies are cleaned up in phase 2b.
        let code_repo_links = self.collect_code_repo_links(&targets.links_to_detach).await;

        for (dataset_id, data_id) in &targets.links_to_detach {
            self.database
                .detach_data_from_dataset(*dataset_id, *data_id)
                .await
                .map_err(|error| {
                    DeleteError::Runtime(format!(
                        "Failed to detach data {data_id} from dataset {dataset_id}: {error}"
                    ))
                })?;
            deleted_links += 1;
        }

        // For data-scoped deletion, drop the `pipeline_runs` history of each
        // affected dataset after detaching: those rows described a dataset
        // composition that no longer exists.
        if request.scope.is_data_item() {
            let mut invalidated_datasets: HashSet<Uuid> = HashSet::new();
            for (dataset_id, _) in &targets.links_to_detach {
                if invalidated_datasets.insert(*dataset_id) {
                    let count = self
                        .database
                        .delete_pipeline_runs_by_dataset(*dataset_id)
                        .await
                        .map_err(|error| {
                            DeleteError::Runtime(format!(
                                "Failed to delete pipeline_runs for dataset {dataset_id}: {error}"
                            ))
                        })?;
                    deleted_pipeline_runs += count as usize;
                }
            }
        }

        for dataset in &targets.datasets_to_delete {
            self.database
                .delete_dataset(dataset.id)
                .await
                .map_err(|error| {
                    DeleteError::Runtime(format!(
                        "Failed to delete dataset '{}': {error}",
                        dataset.name
                    ))
                })?;
            deleted_datasets += 1;
        }

        for data_id in &targets.candidate_data_ids {
            let remaining_links = self
                .database
                .count_data_dataset_links(*data_id)
                .await
                .map_err(|error| {
                    DeleteError::Runtime(format!(
                        "Failed to count links for data {data_id}: {error}"
                    ))
                })?;

            if remaining_links > 0 {
                continue;
            }

            let data = self.database.get_data(*data_id).await.map_err(|error| {
                DeleteError::Runtime(format!("Failed to fetch data {data_id}: {error}"))
            })?;

            // The row goes first, so the reference count below sees the
            // deletion: two concurrent deletes of rows sharing one stored
            // file cannot each count the other and both keep it (Python
            // `delete_data_entity` commits before
            // `remove_data_file_if_unreferenced`).
            self.database.delete_data(*data_id).await.map_err(|error| {
                DeleteError::Runtime(format!("Failed to delete data {data_id}: {error}"))
            })?;
            deleted_data += 1;

            // Stored files are content-addressed, so the rows of the same
            // content in other datasets share them: remove each location
            // only once no row references it any more. Python removes
            // `raw_data_location` and then `original_data_location`, each
            // separately (`SqlAlchemyAdapter.delete_data_entity`); since
            // add runs the loader, the two differ for an image, audio or
            // HTML input.
            let Some(data) = data else { continue };
            let mut locations = vec![(data.raw_data_location.clone(), false)];
            if data.original_data_location != data.raw_data_location {
                locations.push((data.original_data_location.clone(), true));
            }
            for (location, is_original) in locations {
                // A location outside the storage root is the user's own
                // file or an external URL and is never touched (Python
                // `remove_data_file_if_unreferenced`).
                if is_original
                    && !cognee_storage::is_storage_managed(self.storage.base_path(), &location)
                {
                    continue;
                }
                // Held through the count and the delete, so an add cannot
                // claim the file in between; a file an add has claimed is
                // about to be pointed at by its row and is kept (Python
                // `removing_stored_files`).
                let removal = removing_stored_files().await;
                if removal.is_claimed(&self.storage.get_full_path(&location)) {
                    continue;
                }
                let references = self
                    .database
                    .count_data_location_references(&location)
                    .await
                    .map_err(|error| {
                        DeleteError::Runtime(format!(
                            "Failed to count references to the file of data {data_id}: {error}"
                        ))
                    })?;
                if references > 0 {
                    continue;
                }
                match cognee_storage::remove_stored_file(&*self.storage, &removal, &location).await
                {
                    Ok(()) => {
                        deleted_storage += 1;
                    }
                    // Python logs a warning for either location
                    // (`remove_data_file_if_unreferenced`).
                    Err(StorageError::NotFound(_)) => {
                        warn!(
                            data_id = %data.id,
                            location = %location,
                            "storage file already missing"
                        );
                        warnings.push(format!(
                            "Storage file already missing for data {} at '{}'",
                            data.id, location
                        ));
                    }
                    Err(error) => {
                        return Err(DeleteError::Runtime(format!(
                            "Failed to delete storage for data {}: {}",
                            data.id, error
                        )));
                    }
                }
            }
        }

        info!(
            deleted_links,
            deleted_datasets,
            deleted_data,
            deleted_storage,
            "phase 2: relational cleanup completed"
        );

        // ------------------------------------------------------------------
        // Phase 2a: code-repository rebuild marking
        // ------------------------------------------------------------------
        // A dataset's code repositories are extracted together, so the ones
        // that remain still describe a deleted one: drop their
        // `cognify_pipeline` and `code_graph_pipeline` stamps so the next
        // cognify() of the dataset rebuilds them. Only for a data-item delete
        // of a code repository whose dataset survives (Python
        // `datasets.delete_data`: `if not dataset_deleted and was_code_repo`).
        // Runs after the rows are gone, so the survivors are what is read.
        //
        // Rust-only: on one shared graph store, the other datasets whose rows
        // name a deleted repository's path are marked too, for a data-item
        // or a dataset delete. A later load of the same repository owns no
        // node (first writer owns it), so this delete removed nodes they
        // rely on (`code_repo_rebuild::datasets_naming_repo_paths`). Under
        // per-dataset storage their graphs are untouched.
        {
            let deleted: HashSet<Uuid> = targets.datasets_to_delete.iter().map(|d| d.id).collect();
            let mut to_mark = if request.scope.is_data_item() {
                code_repo_links.datasets.clone()
            } else {
                BTreeSet::new()
            };
            if self.dataset_storage.is_none() {
                let sharing = code_repo_rebuild::datasets_naming_repo_paths(
                    self.database.as_ref(),
                    code_repo_links
                        .links
                        .iter()
                        .map(|link| link.repo_path.as_str()),
                )
                .await;
                for dataset_id in sharing {
                    if to_mark.insert(dataset_id) {
                        // Its graph changed: drop its parsed CODE snapshot.
                        cognee_code_graph::query::invalidate_code_graph_snapshots(Some(dataset_id));
                    }
                }
            }
            for dataset_id in to_mark
                .iter()
                .filter(|dataset_id| !deleted.contains(dataset_id))
            {
                cleared_pipeline_statuses +=
                    code_repo_rebuild::mark_dataset_code_repos_for_rebuild(
                        self.database.as_ref(),
                        *dataset_id,
                    )
                    .await;
            }
        }

        // ------------------------------------------------------------------
        // Phase 2b: code-repository working copies (best effort, logged)
        // ------------------------------------------------------------------
        // `.enola-<dataset_id>` snapshots of the detached pairs, and cognee
        // clones no row references any more (see `code_repo_cleanup`).
        self.cleanup_code_repos(code_repo_links.links).await;

        // ------------------------------------------------------------------
        // Phase 3: Hard-mode orphan sweep (degree-one Entity/EntityType nodes)
        // ------------------------------------------------------------------
        //
        // The degree-based sweep is gated to Hard mode to match Python, whose
        // degree-one Entity/EntityType sweep is itself `if mode == "hard"`
        // (legacy_delete.py) and is never reached by the production soft path
        // (datasets.delete_data → legacy_delete(data, "soft")). Running it on
        // Soft as well would make Rust soft-delete *more* destructive than
        // Python (it would remove degree-one nodes Python preserves).
        //
        // TODO(B6.4): Python's main soft path still prunes nodes that become
        // orphaned by the deletion via a provenance/slug-scoped traversal
        // (delete_from_graph_and_vector excludes co-owned slugs), not a global
        // degree sweep. Rust currently leaves those orphans on soft delete.
        // Closing this gap requires a deletion-scoped cleanup rather than the
        // global degree heuristic; tracked for a follow-up.
        //
        // The sweep never removes a node a ledger row still names (SDK-1694
        // O9): Python's ledger delete keeps every slug another row names, and
        // its degree sweep runs only for data with no ledger rows. See
        // `sweep_orphan_nodes`.
        //
        // There is no `EdgeType` sweep here. Cognify only vector-indexes
        // `EdgeType`s (into `EdgeType_relationship_name`), as Python's
        // `index_graph_edges` does, and never writes them as graph nodes, so
        // the former sweep for zero-degree `EdgeType` graph nodes could never
        // find one, yet loaded the whole graph on backends without a native
        // query (SDK-709). Every delete frees the `EdgeType` point of each
        // edge it removes, those that cascade with a deleted node included,
        // once no surviving row claims its text and no surviving edge uses it
        // (`edge_type_points`); this sweep frees those of the edges of the
        // nodes it removes, counted in `deleted_orphan_edge_types`.

        let mut deleted_orphan_entities = 0usize;
        let mut deleted_orphan_entity_types = 0usize;
        let mut deleted_orphan_edge_types = 0usize;

        if matches!(request.mode, DeleteMode::Hard) {
            // The sweep reads the whole store it reaches. Under per-dataset
            // storage that is one dataset's: sweep each dataset an item was
            // detached from (a deleted dataset's databases are gone already).
            let sweep_scopes: Vec<Option<Uuid>> = if self.dataset_storage.is_some() {
                let deleted: HashSet<Uuid> =
                    targets.datasets_to_delete.iter().map(|d| d.id).collect();
                let affected: BTreeSet<Uuid> = targets
                    .links_to_detach
                    .iter()
                    .map(|(dataset_id, _)| *dataset_id)
                    .filter(|dataset_id| !deleted.contains(dataset_id))
                    .collect();
                affected.into_iter().map(Some).collect()
            } else {
                vec![None]
            };
            for scope in sweep_scopes {
                let sweep = self.sweep_orphan_nodes(scope);
                let (oe, oet, oedt, sweep_warnings) = match scope {
                    Some(dataset_id) => with_dataset(dataset_id, sweep).await?,
                    // The shared store's whole-store sweep checks the ledger's
                    // claims, then deletes: under the store lock's exclusive
                    // side, like phase 1, so a cognify of another dataset
                    // cannot claim a node between the two (SDK-1567).
                    None => cognee_core::store_lock::exclusive(sweep).await?,
                };
                deleted_orphan_entities += oe;
                deleted_orphan_entity_types += oet;
                deleted_orphan_edge_types += oedt;
                warnings.extend(sweep_warnings);
            }
        }

        // ------------------------------------------------------------------
        // Phase 4: Search history cleanup
        // ------------------------------------------------------------------

        let deleted_search_queries = match &request.scope {
            // Expanded by `execute` per dataset; history is never deleted for
            // `User` (Python `delete_all` does not, and the table has no tenant).
            DeleteScope::User { .. } => 0,
            DeleteScope::All => self
                .database
                .delete_all_search_history()
                .await
                .map_err(|e| {
                    DeleteError::Runtime(format!("Failed to delete all search history: {e}"))
                })? as usize,
            // Data/Dataset scopes: no-op (no dataset_id on queries table)
            DeleteScope::Data { .. }
            | DeleteScope::Dataset { .. }
            | DeleteScope::DataInDataset { .. }
            | DeleteScope::DatasetById { .. } => 0,
        };

        // ------------------------------------------------------------------
        // Phase 5: Session cache cleanup
        // ------------------------------------------------------------------

        let mut pruned_sessions = false;
        if matches!(request.scope, DeleteScope::All)
            && let Some(session_store) = &self.session_store
        {
            session_store
                .prune()
                .await
                .map_err(|e| DeleteError::Runtime(format!("Failed to prune session cache: {e}")))?;
            pruned_sessions = true;
        }

        let total_deleted =
            deleted_datasets + deleted_data + deleted_graph_nodes + deleted_vector_points;
        tracing::Span::current().record("cognee.result.count", total_deleted);

        info!(
            deleted_datasets,
            deleted_links,
            deleted_data,
            deleted_storage,
            deleted_graph_nodes,
            deleted_vector_points,
            deleted_orphan_entities,
            deleted_orphan_entity_types,
            deleted_orphan_edge_types,
            warning_count = warnings.len(),
            "delete execution completed"
        );
        self.record_forget(&Self::forgotten_datasets(&request.scope, &targets))
            .await;

        Ok(DeleteResult {
            deleted_datasets,
            deleted_dataset_links: deleted_links,
            deleted_data,
            deleted_storage_files: deleted_storage,
            deleted_graph_nodes,
            deleted_graph_edges,
            deleted_vector_points,
            deleted_provenance_nodes,
            deleted_provenance_edges,
            deleted_orphan_entities,
            deleted_orphan_entity_types,
            deleted_orphan_edge_types,
            deleted_pipeline_runs,
            cleared_pipeline_statuses,
            deleted_search_queries,
            pruned_sessions,
            warnings,
            data_id: resolved_data_id(request, &targets),
        })
    }

    async fn execute_memory_only(
        &self,
        request: &DeleteRequest,
        targets: &ResolvedDeleteTargets,
    ) -> Result<DeleteResult, DeleteError> {
        // Phase 1: Graph/vector cleanup only (same logic as normal execute).
        let (artifacts, warnings) = self.cleanup_graph_vector(request, targets).await?;
        let ArtifactCounts {
            graph_nodes: deleted_graph_nodes,
            graph_edges: deleted_graph_edges,
            vector_points: deleted_vector_points,
            provenance_nodes: deleted_provenance_nodes,
            provenance_edges: deleted_provenance_edges,
        } = artifacts;

        // The edges the evidence rows describe are gone, so the rows are stale;
        // the next cognify recaptures them under its own run. Non-fatal, as
        // Python's forget (`forget.py` step 1c): lookups ignore rows whose
        // document is gone, so a failed sweep only leaves garbage.
        let evidence_targets: Vec<(Uuid, Option<Uuid>)> = if request.scope.is_data_item() {
            targets
                .links_to_detach
                .iter()
                .map(|(dataset_id, data_id)| (*dataset_id, Some(*data_id)))
                .collect()
        } else {
            targets
                .datasets_to_delete
                .iter()
                .map(|dataset| (dataset.id, None))
                .collect()
        };
        for (dataset_id, data_id) in evidence_targets {
            if let Err(error) = self
                .database
                .delete_edge_evidence(dataset_id, data_id)
                .await
            {
                warn!(%dataset_id, ?data_id, %error, "forget: unable to remove edge evidence (non-fatal)");
            }
        }

        // Phase 2: Pipeline-status reset.
        //
        // The dataset and data-item variants differ exactly as Python does:
        //
        // * Dataset variant (Python `_forget_dataset_memory`): on every Data
        //   record of the dataset, remove the dataset_id entry from EVERY
        //   pipeline in `pipeline_status` (Python loops over
        //   `list(pipeline_status.keys())`). No `INITIATED` reset row (Python
        //   `dc0b4ad6a`).
        //
        // * Data-item variant (Python `_forget_data_memory`): on that single
        //   Data record, remove the `indexing_pipeline` and `cognify_pipeline`
        //   entries for the dataset; the add stamp and every other pipeline's
        //   (`code_graph_pipeline` included) are kept. No code-repository
        //   rebuild marking: Python's memory-only forget does none.
        let mut cleared_pipeline_statuses = 0usize;
        if request.scope.is_data_item() {
            for (dataset_id, data_id) in &targets.links_to_detach {
                let changed = self
                    .database
                    .reset_data_pipeline_status(
                        *data_id,
                        *dataset_id,
                        code_repo_rebuild::DATA_MEMORY_RESET_PIPELINE_NAMES,
                    )
                    .await
                    .map_err(|e| {
                        DeleteError::Runtime(format!(
                            "Failed to reset pipeline_status for data {data_id} in dataset {dataset_id}: {e}"
                        ))
                    })?;
                cleared_pipeline_statuses += usize::from(changed);
            }
        } else {
            for dataset in &targets.datasets_to_delete {
                cleared_pipeline_statuses += self
                    .database
                    .clear_pipeline_status_for_dataset(dataset.id)
                    .await
                    .map_err(|e| {
                        DeleteError::Runtime(format!(
                            "Failed to clear pipeline_status for dataset '{}': {e}",
                            dataset.name
                        ))
                    })?;
            }
        }

        info!(
            deleted_graph_nodes,
            deleted_vector_points, "memory-only delete completed"
        );
        self.record_forget(&Self::forgotten_datasets(&request.scope, targets))
            .await;

        Ok(DeleteResult {
            deleted_datasets: 0,
            deleted_dataset_links: 0,
            deleted_data: 0,
            deleted_storage_files: 0,
            deleted_graph_nodes,
            deleted_graph_edges,
            deleted_vector_points,
            deleted_provenance_nodes,
            deleted_provenance_edges,
            deleted_orphan_entities: 0,
            deleted_orphan_entity_types: 0,
            deleted_orphan_edge_types: 0,
            deleted_pipeline_runs: 0,
            cleared_pipeline_statuses,
            deleted_search_queries: 0,
            pruned_sessions: false,
            warnings,
            data_id: resolved_data_id(request, targets),
        })
    }

    pub async fn data_ids_to_delete(
        &self,
        request: &DeleteRequest,
    ) -> Result<Vec<Uuid>, DeleteError> {
        let targets = self.resolve_targets(request).await?;
        self.compute_deletable_data_ids(&targets).await
    }

    /// Record the delete as a `forget` row on every dataset it touched — the
    /// change Python's `forget()` records as its operation row. A watermarked
    /// improve stage counts every non-read row written after its stamp, so a
    /// delete must leave one: a delete writes no other `pipeline_runs` row (no
    /// `INITIATED` reset, as in Python). `None` (scope `All`) records one
    /// dataset-less row.
    ///
    /// Best effort: the delete already happened, and a missed row only costs
    /// a stale index until the next write, so a failure is logged.
    async fn record_forget(&self, dataset_ids: &BTreeSet<Option<Uuid>>) {
        let Some(repo) = self.pipeline_run_repo.as_ref() else {
            return;
        };
        let pipeline = Uuid::new_v5(&Uuid::NAMESPACE_OID, FORGET_PIPELINE_NAME.as_bytes());
        for dataset_id in dataset_ids {
            if let Err(e) = repo
                .log_pipeline_run(
                    Uuid::new_v4(),
                    pipeline,
                    FORGET_PIPELINE_NAME,
                    *dataset_id,
                    PipelineRunStatus::Completed,
                    None,
                )
                .await
            {
                warn!(?dataset_id, "could not record the forget row: {e}");
            }
        }
    }

    /// The datasets a resolved delete touches, for [`Self::record_forget`].
    fn forgotten_datasets(
        scope: &DeleteScope,
        targets: &ResolvedDeleteTargets,
    ) -> BTreeSet<Option<Uuid>> {
        if matches!(scope, DeleteScope::All) {
            return BTreeSet::from([None]);
        }
        targets
            .datasets_to_delete
            .iter()
            .map(|dataset| Some(dataset.id))
            .chain(
                targets
                    .links_to_detach
                    .iter()
                    .map(|(dataset_id, _)| Some(*dataset_id)),
            )
            .collect()
    }
    // ==================================================================
    // Graph/vector cleanup helpers
    // ==================================================================

    /// Phase 1 of an executed delete, shared by the full and the memory-only
    /// run: the graph/vector cleanup of the resolved `targets` — the whole
    /// store for `All`, else each deleted dataset, then (for a data-item
    /// scope) each deletable item in each dataset it is detached from.
    ///
    /// In a shared store (no [`Self::with_dataset_storage`]) the phase runs
    /// under the exclusive side of the [store lock](cognee_core::store_lock),
    /// from its claimant checks through its last graph and vector delete, so a
    /// cognify of another dataset cannot claim an artifact between the check
    /// that found it unclaimed and its removal (SDK-1567). Taken after the
    /// dataset locks [`Self::execute`] holds. Under per-dataset storage no
    /// artifact is shared, and the lock is not taken.
    async fn cleanup_graph_vector(
        &self,
        request: &DeleteRequest,
        targets: &ResolvedDeleteTargets,
    ) -> Result<(ArtifactCounts, Vec<String>), DeleteError> {
        let cleanup = self.cleanup_graph_vector_unlocked(request, targets);
        if self.dataset_storage.is_some() {
            cleanup.await
        } else {
            cognee_core::store_lock::exclusive(cleanup).await
        }
    }

    /// [`Self::cleanup_graph_vector`] without the store lock.
    async fn cleanup_graph_vector_unlocked(
        &self,
        request: &DeleteRequest,
        targets: &ResolvedDeleteTargets,
    ) -> Result<(ArtifactCounts, Vec<String>), DeleteError> {
        if matches!(request.scope, DeleteScope::All) {
            // Fast-path: wipe entire graph and all vector collections; the
            // ledger, read first, sizes the report.
            let counts = self.count_graph_vector_artifacts(targets).await?;
            return Ok((counts, self.cleanup_all().await?));
        }

        let mut counts = ArtifactCounts::default();
        let mut warnings = Vec::new();

        // Dataset-scoped cleanup
        for dataset in &targets.datasets_to_delete {
            let (dataset_counts, gv_warnings) = self.cleanup_dataset(dataset.id).await?;
            counts += dataset_counts;
            warnings.extend(gv_warnings);
        }

        // Data-scoped cleanup (for single data item deletion), of the data
        // ids that will actually be deleted.
        if request.scope.is_data_item() {
            for (data_id, dataset_id) in self.data_item_cleanups(targets).await? {
                let (data_counts, gv_warnings) = self.cleanup_data(data_id, dataset_id).await?;
                counts += data_counts;
                warnings.extend(gv_warnings);
            }
        }
        Ok((counts, warnings))
    }

    /// The `(data_id, dataset_id)` pairs a data-item delete of `targets`
    /// cleans up, in the order it does: each deletable item
    /// ([`Self::compute_deletable_data_ids`]) in each dataset it is detached
    /// from.
    async fn data_item_cleanups(
        &self,
        targets: &ResolvedDeleteTargets,
    ) -> Result<Vec<(Uuid, Uuid)>, DeleteError> {
        let deletable_data_ids = self.compute_deletable_data_ids(targets).await?;
        let mut pairs = Vec::new();
        for data_id in &deletable_data_ids {
            for (dataset_id, did) in &targets.links_to_detach {
                if did == data_id {
                    pairs.push((*data_id, *dataset_id));
                }
            }
        }
        Ok(pairs)
    }

    /// The graph edges a data-item delete of `targets` removes in its
    /// data-scoped cleanup (`cleanup_data`), for the preview: the same
    /// selection per `(data_id, dataset_id)` pair, from the ledger as it is
    /// now. A pair whose dataset the delete also deletes counts nothing here:
    /// the dataset's cleanup, which runs first and is counted by
    /// [`Self::count_graph_vector_artifacts`], takes the item's rows with it.
    /// Without a graph database the run removes no edge and neither does the
    /// preview.
    async fn count_data_item_graph_edges(
        &self,
        targets: &ResolvedDeleteTargets,
    ) -> Result<usize, DeleteError> {
        if self.graph_db.is_none() {
            return Ok(0);
        }
        let deleted: HashSet<Uuid> = targets.datasets_to_delete.iter().map(|d| d.id).collect();
        let mut count = 0usize;
        for (data_id, dataset_id) in self.data_item_cleanups(targets).await? {
            if deleted.contains(&dataset_id) {
                continue;
            }
            let selection = self.data_item_selection(data_id, dataset_id).await?;
            count += graph_edge_count(&selection.graph_edges());
        }
        Ok(count)
    }

    /// The ledger rows a data-scoped delete of `data_id` in `dataset_id`
    /// acts on (see `cleanup_data_in_scope`).
    async fn data_item_selection(
        &self,
        data_id: Uuid,
        dataset_id: Uuid,
    ) -> Result<DataItemSelection, DeleteError> {
        let nodes = self
            .database
            .get_unique_nodes_for_data(data_id, dataset_id, self.claimant_scope())
            .await
            .map_err(|e| {
                DeleteError::Runtime(format!(
                    "Failed to get unique provenance nodes for data {data_id}: {e}"
                ))
            })?;

        let unique_edges = self
            .database
            .get_unique_edges_for_data(data_id, dataset_id, self.claimant_scope())
            .await
            .map_err(|e| {
                DeleteError::Runtime(format!(
                    "Failed to get unique provenance edges for data {data_id}: {e}"
                ))
            })?;

        // Structural edges (`is_part_of`, `contains`, `is_a`, ...) have one
        // row per producing document since SDK-1694 O5a, and since O6 no
        // nil-`data_id` row beside them: the query above selects the item's own
        // by triple, like any of its edges. A database written before then
        // holds nil rows instead, which no `data_id` names; find those through
        // their endpoints. Each has an endpoint in `nodes`, so its edge leaves
        // the graph with it: its `EdgeType` text is weighed and its legacy
        // `Triplet_text` point goes (Rust's cognify never wrote one for a
        // structural edge, but Python's did, for every graph edge).
        let structural_edges = self
            .database
            .get_structural_edges_for_data(data_id, dataset_id, self.claimant_scope())
            .await
            .map_err(|e| {
                DeleteError::Runtime(format!(
                    "Failed to get structural provenance edges for data {data_id}: {e}"
                ))
            })?;

        // The item's edges no other owner claims, of those the ones that
        // leave the graph: with an endpoint, or removed directly because the
        // item held their last per-document row.
        let tenants = self.ledger_tenants_of(&[dataset_id]).await?;
        let edges = removed_edges(&unique_edges, &nodes, &tenants);
        let foreign_tenant_warning = foreign_tenant_edges_warning(&unique_edges, &nodes, &tenants);
        let selected_edges = unique_edges.len();
        Ok(DataItemSelection {
            nodes,
            edges,
            selected_edges,
            structural_edges,
            foreign_tenant_warning,
        })
    }

    /// Fast-path for `DeleteScope::All`: wipe entire graph and all vector
    /// collections, and return the warnings. What goes is counted from the
    /// ledger beforehand (`count_graph_vector_artifacts`), since the wipe
    /// cannot say; the dataset cascade in phase 2 removes the ledger rows.
    async fn cleanup_all(&self) -> Result<Vec<String>, DeleteError> {
        if let Some(storage) = &self.dataset_storage {
            // Every dataset's own databases; there is no shared store to wipe.
            storage.drop_all_dataset_storage().await.map_err(|e| {
                DeleteError::GraphCleanup(format!("Failed to drop per-dataset storage: {e}"))
            })?;
            return Ok(Vec::new());
        }
        let mut warnings = Vec::new();

        // --- Graph ---
        if let Some(graph_db) = &self.graph_db {
            graph_db
                .delete_graph()
                .await
                .map_err(|e| DeleteError::GraphCleanup(format!("Failed to delete graph: {e}")))?;
        } else {
            warnings
                .push("Graph DB not configured; graph artifacts were not cleaned up.".to_string());
        }

        // --- Vector ---
        if let Some(vector_db) = &self.vector_db {
            let mut collections = vector_db.list_collections().await.map_err(|e| {
                DeleteError::VectorCleanup(format!("Failed to list vector collections: {e}"))
            })?;

            if collections.is_empty() {
                // Fallback to the known list, plus every collection the
                // ownership ledger says was written: a runtime graph schema
                // indexes into `{Model}_{field}` collections no fixed list can
                // name. The rows are still there — the dataset cascade that
                // removes them runs after this phase.
                let mut known: BTreeSet<(String, String)> = FALLBACK_VECTOR_COLLECTIONS
                    .iter()
                    .map(|(dt, fn_)| (dt.to_string(), fn_.to_string()))
                    .collect();
                known.extend(self.ledger_vector_collections().await?);
                collections = known.into_iter().collect();
            }

            for (data_type, field_name) in &collections {
                let exists = vector_db
                    .has_collection(data_type, field_name)
                    .await
                    .map_err(|e| {
                        DeleteError::VectorCleanup(format!(
                            "Failed to check vector collection {data_type}_{field_name}: {e}"
                        ))
                    })?;

                if exists {
                    vector_db
                        .delete_collection(data_type, field_name)
                        .await
                        .map_err(|e| {
                            DeleteError::VectorCleanup(format!(
                                "Failed to delete vector collection {data_type}_{field_name}: {e}"
                            ))
                        })?;
                }
            }
        } else {
            warnings.push(
                "Vector DB not configured; vector artifacts were not cleaned up.".to_string(),
            );
        }

        Ok(warnings)
    }

    /// Every `(data_type, field_name)` collection a provenance node row names
    /// through its `node_type` and `indexed_fields`, across all datasets.
    async fn ledger_vector_collections(&self) -> Result<BTreeSet<(String, String)>, DeleteError> {
        let mut collections = BTreeSet::new();
        let datasets = self.database.list_datasets().await.map_err(|e| {
            DeleteError::Runtime(format!("Failed to list datasets for vector cleanup: {e}"))
        })?;
        for dataset in datasets {
            let nodes = self
                .database
                .get_nodes_by_dataset(dataset.id)
                .await
                .map_err(|e| {
                    DeleteError::Runtime(format!(
                        "Failed to get provenance nodes for dataset {}: {e}",
                        dataset.id
                    ))
                })?;
            for node in nodes {
                for field in parse_indexed_fields(&node.indexed_fields) {
                    collections.insert((node.node_type.clone(), field));
                }
            }
        }
        Ok(collections)
    }

    /// Every provenance node row of `dataset_id`.
    async fn dataset_node_rows(&self, dataset_id: Uuid) -> Result<Vec<GraphNode>, DeleteError> {
        self.database
            .get_nodes_by_dataset(dataset_id)
            .await
            .map_err(|e| {
                DeleteError::Runtime(format!(
                    "Failed to get provenance nodes for dataset {dataset_id}: {e}"
                ))
            })
    }

    /// How many provenance node rows `dataset_id` has.
    async fn dataset_node_count(&self, dataset_id: Uuid) -> Result<usize, DeleteError> {
        self.database
            .count_nodes_by_dataset(dataset_id)
            .await
            .map_err(|e| {
                DeleteError::Runtime(format!(
                    "Failed to count provenance nodes for dataset {dataset_id}: {e}"
                ))
            })
    }

    /// Dataset-scoped cleanup: remove graph nodes and vector points based on
    /// the provenance `nodes`/`edges` tables. Returns what it removed and the
    /// warnings.
    async fn cleanup_dataset(
        &self,
        dataset_id: Uuid,
    ) -> Result<(ArtifactCounts, Vec<String>), DeleteError> {
        let mut warnings = Vec::new();
        let mut graph_node_count = 0usize;
        let mut graph_edge_total = 0usize;
        let mut vector_point_count = 0usize;

        let edges = self
            .database
            .get_edges_by_dataset(dataset_id)
            .await
            .map_err(|e| {
                DeleteError::Runtime(format!(
                    "Failed to get provenance edges for dataset {dataset_id}: {e}"
                ))
            })?;
        let prov_edge_count = edges.len();
        let prov_node_count;

        if let Some(storage) = &self.dataset_storage {
            let nodes = self.dataset_node_rows(dataset_id).await?;
            prov_node_count = nodes.len();
            // The dataset's own databases go whole: nothing in them belongs to
            // another dataset. Done even when the ledger is empty, so a
            // provisioned-but-never-cognified dataset leaves nothing behind.
            storage
                .drop_dataset_storage(dataset_id)
                .await
                .map_err(|e| {
                    DeleteError::GraphCleanup(format!(
                        "Failed to drop the storage of dataset {dataset_id}: {e}"
                    ))
                })?;
            // The dataset's own vector store is gone and was never reachable
            // from here, so no legacy `Triplet_text` point is counted; the
            // preview counts the same way.
            let (gn, vp) = ledger_artifact_counts(&nodes);
            graph_node_count += gn;
            graph_edge_total += graph_edge_count(&edges);
            vector_point_count += vp;
        } else {
            // Only the count of the dataset's node rows is needed here: what
            // leaves the stores is the unshared subset, selected below.
            prov_node_count = self.dataset_node_count(dataset_id).await?;
            if prov_node_count == 0 && edges.is_empty() {
                return Ok((ArtifactCounts::default(), warnings));
            }

            // One shared store: only what no other dataset's row claims
            // leaves it (SDK-948; Python's `get_global_dataset_related_nodes`).
            // Every ledger row of the dataset still goes below, so a shared
            // artifact goes with the last dataset that names it.
            let dataset_ids = [dataset_id];
            let unique_nodes = self
                .database
                .get_unique_nodes_for_datasets(&dataset_ids)
                .await
                .map_err(|e| {
                    DeleteError::Runtime(format!(
                        "Failed to get unshared provenance nodes for dataset {dataset_id}: {e}"
                    ))
                })?;
            let unique_edges = self
                .database
                .get_unique_edges_for_datasets(&dataset_ids)
                .await
                .map_err(|e| {
                    DeleteError::Runtime(format!(
                        "Failed to get unshared provenance edges for dataset {dataset_id}: {e}"
                    ))
                })?;
            let tenants = self.ledger_tenants_of(&dataset_ids).await?;
            let removed = removed_edges(&unique_edges, &unique_nodes, &tenants);
            warnings.extend(foreign_tenant_edges_warning(
                &unique_edges,
                &unique_nodes,
                &tenants,
            ));
            // The edges that leave the graph: the removed rows, and the
            // dataset's other rows with a deleted endpoint.
            let leaving = triplet_edges(&edges, &removed, &unique_nodes);
            // Only those free their `EdgeType` text, as on the data-scoped
            // delete and the run sweep: an edge that stays in the graph keeps
            // its point, even when the row of the dataset that still produces
            // it records another text (SDK-1565: a document that found the
            // edge already in the graph records no default `edge_text`).
            // Every edge incident to a deleted node leaves too, named by a row
            // or not (SDK-709, SDK-1879): read them before the nodes go.
            // Only a store that still holds the legacy collection has points
            // to free (SDK-2041).
            let (edge_types_stored, sw) =
                edge_type_points::edge_type_points_stored(self.vector_db.as_ref()).await;
            warnings.extend(sw);
            let (edge_type_ids, edge_texts) = if edge_types_stored {
                let (cascaded, cw) = edge_type_points::incident_edge_texts(
                    self.graph_db.as_ref(),
                    &graph_node_ids(&unique_nodes),
                )
                .await;
                warnings.extend(cw);
                self.edge_type_ids_unclaimed_outside(&dataset_ids, &leaving, &cascaded)
                    .await?
            } else {
                Default::default()
            };

            // --- Graph cleanup ---
            let (gn, gw) = delete_graph_artifacts(self.graph_db.as_ref(), &unique_nodes).await?;
            graph_node_count += gn;
            warnings.extend(gw);
            warnings.extend(
                delete_unowned_edges(self.graph_db.as_ref(), &removed, &unique_nodes).await?,
            );
            if self.graph_db.is_some() {
                graph_edge_total += graph_edge_count(&leaving);
            }
            // Of those, the points no edge left in the graph still uses.
            let unused = edge_type_points::points_no_edge_uses(
                self.graph_db.as_ref(),
                self.vector_db.as_ref(),
                &edge_texts,
                edge_type_ids,
            )
            .await;
            warnings.extend(unused.warnings);

            // --- Vector cleanup ---
            let (vp, vw) = delete_vector_artifacts(
                self.vector_db.as_ref(),
                &unique_nodes,
                &leaving,
                &unused.ids,
                unused.known_to_exist,
            )
            .await?;
            vector_point_count += vp;
            warnings.extend(vw);
        }

        // --- Provenance cleanup ---
        // Note: for dataset deletion, the FK CASCADE on dataset_id will handle
        // this automatically when the dataset record is deleted. But we call
        // it explicitly to be safe and consistent.
        self.database
            .delete_provenance_edges_for_dataset(dataset_id)
            .await
            .map_err(|e| {
                DeleteError::Runtime(format!(
                    "Failed to delete provenance edges for dataset {dataset_id}: {e}"
                ))
            })?;
        self.database
            .delete_provenance_nodes_for_dataset(dataset_id)
            .await
            .map_err(|e| {
                DeleteError::Runtime(format!(
                    "Failed to delete provenance nodes for dataset {dataset_id}: {e}"
                ))
            })?;

        Ok((
            ArtifactCounts {
                graph_nodes: graph_node_count,
                graph_edges: graph_edge_total,
                vector_points: vector_point_count,
                provenance_nodes: prov_node_count,
                provenance_edges: prov_edge_count,
            },
            warnings,
        ))
    }

    /// Data-scoped cleanup: remove graph nodes and vector points for a single
    /// data item, using only the slugs no other owner claims
    /// ([`Self::claimant_scope`]). Returns what it removed and the warnings.
    ///
    /// Note: the provenance counts are ALL provenance rows for this
    /// `(data_id, dataset_id)` pair, not just the unique ones used for
    /// graph/vector cleanup.
    async fn cleanup_data(
        &self,
        data_id: Uuid,
        dataset_id: Uuid,
    ) -> Result<(ArtifactCounts, Vec<String>), DeleteError> {
        // In the dataset's scope: under per-dataset storage the item's
        // artifacts live in that dataset's own databases.
        with_dataset(dataset_id, self.cleanup_data_in_scope(data_id, dataset_id)).await
    }

    async fn cleanup_data_in_scope(
        &self,
        data_id: Uuid,
        dataset_id: Uuid,
    ) -> Result<(ArtifactCounts, Vec<String>), DeleteError> {
        let mut warnings = Vec::new();
        let mut graph_node_count = 0usize;
        let mut graph_edge_total = 0usize;
        let mut vector_point_count = 0usize;

        let selection = self.data_item_selection(data_id, dataset_id).await?;

        // Count ALL provenance rows (not just unique) before deletion, because
        // we delete all rows for this (data_id, dataset_id) pair.
        let all_prov_nodes = self
            .database
            .get_provenance_node_count_for_data(data_id, dataset_id)
            .await
            .map_err(|e| {
                DeleteError::Runtime(format!(
                    "Failed to count provenance nodes for data {data_id}: {e}"
                ))
            })?;
        let all_prov_edges = self
            .database
            .get_provenance_edge_count_for_data(data_id, dataset_id)
            .await
            .map_err(|e| {
                DeleteError::Runtime(format!(
                    "Failed to count provenance edges for data {data_id}: {e}"
                ))
            })?;

        if selection.nodes.is_empty()
            && selection.selected_edges == 0
            && selection.structural_edges.is_empty()
            && all_prov_nodes == 0
            && all_prov_edges == 0
        {
            return Ok((ArtifactCounts::default(), warnings));
        }
        let leaving = selection.graph_edges();
        let DataItemSelection {
            nodes,
            edges,
            structural_edges,
            foreign_tenant_warning,
            ..
        } = selection;
        warnings.extend(foreign_tenant_warning);

        // The `EdgeType` points the leaving edges free, weighed against the
        // ledger before the graph cleanup: a row that records no text is read
        // from its edge, and every edge incident to a deleted node is read
        // too, as it goes with the node whether or not a row names it
        // (SDK-709, SDK-1879). Only a store that still holds the legacy
        // collection has points to free (SDK-2041).
        let (edge_types_stored, sw) =
            edge_type_points::edge_type_points_stored(self.vector_db.as_ref()).await;
        warnings.extend(sw);
        let (edge_type_ids, edge_texts) = if edge_types_stored {
            let (cascaded, cw) = edge_type_points::incident_edge_texts(
                self.graph_db.as_ref(),
                &graph_node_ids(&nodes),
            )
            .await;
            warnings.extend(cw);
            self.edge_type_ids_to_delete(data_id, dataset_id, &edges, &structural_edges, &cascaded)
                .await?
        } else {
            Default::default()
        };

        // --- Graph cleanup ---
        let (gn, gw) = delete_graph_artifacts(self.graph_db.as_ref(), &nodes).await?;
        graph_node_count += gn;
        warnings.extend(gw);
        warnings.extend(delete_unowned_edges(self.graph_db.as_ref(), &edges, &nodes).await?);
        if self.graph_db.is_some() {
            graph_edge_total += graph_edge_count(&leaving);
        }
        // Of those, the points no edge left in the graph still uses.
        let unused = edge_type_points::points_no_edge_uses(
            self.graph_db.as_ref(),
            self.vector_db.as_ref(),
            &edge_texts,
            edge_type_ids,
        )
        .await;
        warnings.extend(unused.warnings);

        // --- Vector cleanup ---
        let (vp, vw) = delete_vector_artifacts(
            self.vector_db.as_ref(),
            &nodes,
            &leaving,
            &unused.ids,
            unused.known_to_exist,
        )
        .await?;
        vector_point_count += vp;
        warnings.extend(vw);

        // --- Provenance cleanup ---
        // The structural rows go by the ids selected above, not by re-running
        // their predicate, so the rows removed are exactly the rows whose
        // `EdgeType` texts were just weighed. A row a concurrent cognify writes
        // in between stays, still claiming its text, for a later delete.
        //
        // No transaction spans the select and this delete, as for the item's
        // other rows: the graph and vector deletes run in between, and holding
        // a relational write transaction across them would block every writer
        // (on SQLite, the whole database) for the duration of remote I/O while
        // still not making those stores atomic with the ledger. The ledger goes
        // last so that a failed graph or vector step leaves it in place for a
        // retry to find the same artifacts.
        let structural_ids: Vec<Uuid> = structural_edges.iter().map(|row| row.id).collect();
        let structural_deleted = self
            .database
            .delete_provenance_edges_by_ids(&structural_ids)
            .await
            .map_err(|e| {
                DeleteError::Runtime(format!(
                    "Failed to delete structural provenance edges for data {data_id}: {e}"
                ))
            })?;
        // Bounded by `structural_ids.len()`, so the conversion cannot saturate.
        let all_prov_edges = all_prov_edges
            .saturating_add(usize::try_from(structural_deleted).unwrap_or(usize::MAX));
        self.database
            .delete_provenance_edges_for_data(data_id, dataset_id)
            .await
            .map_err(|e| {
                DeleteError::Runtime(format!(
                    "Failed to delete provenance edges for data {data_id}: {e}"
                ))
            })?;
        self.database
            .delete_provenance_nodes_for_data(data_id, dataset_id)
            .await
            .map_err(|e| {
                DeleteError::Runtime(format!(
                    "Failed to delete provenance nodes for data {data_id}: {e}"
                ))
            })?;

        Ok((
            ArtifactCounts {
                graph_nodes: graph_node_count,
                graph_edges: graph_edge_total,
                vector_points: vector_point_count,
                provenance_nodes: all_prov_nodes,
                provenance_edges: all_prov_edges,
            },
            warnings,
        ))
    }

    /// The `EdgeType` point ids a data-scoped delete may remove.
    ///
    /// Every candidate text comes from an edge the item owns outright: its
    /// unique semantic edges and the structural rows attributed to it. A point
    /// is dropped from the set when any surviving ledger row still claims the
    /// same retrieval text, because the id is many-to-one over edges: every
    /// `is_part_of` edge in the store shares one point. Only the candidates
    /// are looked up, so the query reads the rows that could claim one of
    /// them rather than every edge row in the database.
    /// [`ledger_tenants`] of these datasets, as the database has them. A
    /// dataset that is gone contributes nothing; a failed lookup is an error,
    /// not a silent narrowing of the candidates (SDK-1565 S4). It runs before
    /// the cleanup of the dataset (or item) it serves removes anything, so
    /// that cleanup can be retried. In a delete of several datasets
    /// (`execute_datasets_by_id`) the datasets cleaned up before the failing
    /// one stay deleted: the run stops with a [`DeleteError::Partial`] that
    /// reports them, and a retry has only the rest to do.
    async fn ledger_tenants_of(
        &self,
        dataset_ids: &[Uuid],
    ) -> Result<Vec<Option<Uuid>>, DeleteError> {
        let mut datasets = Vec::new();
        for dataset_id in dataset_ids {
            let dataset = self
                .database
                .get_dataset_by_id(*dataset_id)
                .await
                .map_err(|e| {
                    DeleteError::Runtime(format!(
                        "Failed to read dataset {dataset_id} for its ledger tenant: {e}"
                    ))
                })?;
            datasets.extend(dataset);
        }
        Ok(ledger_tenants(datasets.iter()))
    }

    /// The `EdgeType` retrieval texts a delete weighs for the rows `edges`
    /// (whose edges leave the graph): each row's own text and, for a row that
    /// records none, the text the graph edge carries (see
    /// [`graph_retrieval_texts`]), plus the texts `cascaded` of the edges
    /// incident to the deleted nodes
    /// ([`edge_type_points::incident_edge_texts`]). Called before the graph
    /// cleanup, while the edges are still there.
    async fn edge_text_candidates(&self, edges: &[GraphEdge], cascaded: &[String]) -> Vec<String> {
        let mut candidates: BTreeSet<String> =
            retrieval_text_candidates(edges).into_iter().collect();
        candidates.extend(graph_retrieval_texts(self.graph_db.as_ref(), edges).await);
        candidates.extend(cascaded.iter().cloned());
        candidates.into_iter().collect()
    }

    async fn edge_type_ids_to_delete(
        &self,
        data_id: Uuid,
        dataset_id: Uuid,
        edges: &[GraphEdge],
        structural_edges: &[GraphEdge],
        cascaded: &[String],
    ) -> Result<(BTreeSet<Uuid>, Vec<String>), DeleteError> {
        let leaving: Vec<GraphEdge> = edges.iter().chain(structural_edges).cloned().collect();
        let candidates = self.edge_text_candidates(&leaving, cascaded).await;
        if candidates.is_empty() {
            return Ok((BTreeSet::new(), candidates));
        }
        let claimed = self
            .database
            .get_edge_retrieval_texts_claimed_outside_data(
                data_id,
                dataset_id,
                self.claimant_scope(),
                &candidates,
            )
            .await
            .map_err(|e| {
                DeleteError::Runtime(format!(
                    "Failed to get surviving edge texts for data {data_id}: {e}"
                ))
            })?;
        Ok((
            edge_type_points::unclaimed_points(&candidates, claimed),
            candidates,
        ))
    }

    /// The `EdgeType` point ids a delete of `dataset_ids` may remove from a
    /// shared store: the retrieval texts of `edges` (the datasets' edge rows
    /// whose edge leaves the graph) that no live edge row outside those
    /// datasets still produces.
    ///
    /// The dataset-scoped sibling of [`Self::edge_type_ids_to_delete`]. Python
    /// deletes the point of every deleted edge's text on this path
    /// (`delete_from_graph_and_vector`); Rust keeps the check its data-scoped
    /// delete and run sweep already make, because every dataset's structural
    /// edges (`is_part_of`, `contains`, ...) share one point per text.
    async fn edge_type_ids_unclaimed_outside(
        &self,
        dataset_ids: &[Uuid],
        edges: &[GraphEdge],
        cascaded: &[String],
    ) -> Result<(BTreeSet<Uuid>, Vec<String>), DeleteError> {
        let candidates = self.edge_text_candidates(edges, cascaded).await;
        if candidates.is_empty() {
            return Ok((BTreeSet::new(), candidates));
        }
        let claimed = self
            .database
            .get_edge_retrieval_texts_claimed_outside_datasets(dataset_ids, &candidates)
            .await
            .map_err(|e| {
                DeleteError::Runtime(format!(
                    "Failed to get surviving edge texts outside datasets {dataset_ids:?}: {e}"
                ))
            })?;
        Ok((
            edge_type_points::unclaimed_points(&candidates, claimed),
            candidates,
        ))
    }

    /// Hard-mode orphan sweep: find and delete degree-one Entity/EntityType
    /// nodes from the graph and their corresponding vector points.
    ///
    /// A node any ledger row still names is kept, an `Entity` as well as an
    /// `EntityType` (SDK-1694 O6, O9). The data-scoped delete already removed
    /// what the deleted document alone claimed, so a degree-one node a row
    /// still names is another document's — an ontology class (`class`,
    /// `organization`) whose only edge is its `is_a`, or a type one entity
    /// still has — not an orphan. Python never removes a node another ledger
    /// row names (`get_global_data_related_nodes`, nil rows included), and
    /// runs its degree-one sweep only for data the ledger does not know
    /// (`legacy_delete`); a legacy nil-`data_id` row is therefore a claim
    /// here too. What the sweep still removes is a node no row names.
    /// `dataset_id` narrows the claims to one dataset under per-dataset
    /// storage, where the sweep reads that dataset's graph alone. The claims
    /// of both node kinds are read in one batched lookup.
    ///
    /// The one edge of each removed node goes with it. Its `EdgeType` point
    /// is freed when no ledger row claims its text and no edge left in the
    /// graph uses it (SDK-709; see [`Self::sweep_edge_type_points`]).
    ///
    /// Returns `(orphan_entities, orphan_entity_types, freed_edge_type_points,
    /// warnings)`.
    async fn sweep_orphan_nodes(
        &self,
        dataset_id: Option<Uuid>,
    ) -> Result<(usize, usize, usize, Vec<String>), DeleteError> {
        let mut warnings = Vec::new();

        let graph_db = match &self.graph_db {
            Some(db) => db,
            None => {
                warnings
                    .push("Graph DB not configured; hard-mode orphan sweep skipped.".to_string());
                return Ok((0, 0, 0, warnings));
            }
        };

        let mut orphan_entities = graph_db.get_degree_one_nodes("Entity").await.map_err(|e| {
            DeleteError::GraphCleanup(format!("Failed to query degree-one Entity nodes: {e}"))
        })?;

        let mut orphan_types = graph_db
            .get_degree_one_nodes("EntityType")
            .await
            .map_err(|e| {
                DeleteError::GraphCleanup(format!(
                    "Failed to query degree-one EntityType nodes: {e}"
                ))
            })?;
        if !orphan_entities.is_empty() || !orphan_types.is_empty() {
            let slugs: Vec<Uuid> = orphan_entities
                .iter()
                .chain(orphan_types.iter())
                .filter_map(|(id, _)| Uuid::parse_str(id).ok())
                .collect();
            let claimed: HashSet<String> = self
                .database
                .get_claimed_node_slugs(&slugs, dataset_id)
                .await
                .map_err(|e| {
                    DeleteError::Runtime(format!(
                        "Failed to read the ledger claims on degree-one Entity and EntityType nodes: {e}"
                    ))
                })?
                .into_iter()
                .map(|slug| slug.to_string())
                .collect();
            // The graph ids are `Uuid::to_string()`s, as the claims are.
            orphan_entities.retain(|(id, _)| !claimed.contains(id));
            orphan_types.retain(|(id, _)| !claimed.contains(id));
        }

        let entity_count = orphan_entities.len();
        let type_count = orphan_types.len();

        if entity_count == 0 && type_count == 0 {
            return Ok((0, 0, 0, warnings));
        }

        // Collect all orphan node IDs for graph deletion
        let all_orphan_ids: Vec<String> = orphan_entities
            .iter()
            .chain(orphan_types.iter())
            .map(|(id, _)| id.clone())
            .collect();

        // The texts of the edges that go with the orphans, read while they
        // are still in the graph, and those of them no ledger row claims;
        // none when the store holds no legacy collection (SDK-2041).
        let (edge_types_stored, sw) =
            edge_type_points::edge_type_points_stored(self.vector_db.as_ref()).await;
        warnings.extend(sw);
        let (cascaded, cw) = if edge_types_stored {
            edge_type_points::incident_edge_texts(Some(graph_db), &all_orphan_ids).await
        } else {
            (Vec::new(), None)
        };
        warnings.extend(cw);
        let unclaimed = self.unclaimed_sweep_points(dataset_id, &cascaded).await;
        let unclaimed = match unclaimed {
            Ok(points) => points,
            Err(message) => {
                warnings.push(message);
                BTreeSet::new()
            }
        };

        // Delete from vector DB (if configured)
        if let Some(vector_db) = &self.vector_db {
            // Entity orphans → Entity/name collection
            if !orphan_entities.is_empty() {
                let entity_uuids: Vec<Uuid> = orphan_entities
                    .iter()
                    .filter_map(|(id, _)| Uuid::parse_str(id).ok())
                    .collect();
                if !entity_uuids.is_empty()
                    && vector_db
                        .has_collection("Entity", "name")
                        .await
                        .unwrap_or(false)
                {
                    vector_db
                        .delete_points("Entity", "name", &entity_uuids)
                        .await
                        .map_err(|e| {
                            DeleteError::VectorCleanup(format!(
                                "Failed to delete orphan Entity vector points: {e}"
                            ))
                        })?;
                }
            }

            // EntityType orphans → EntityType/name collection
            if !orphan_types.is_empty() {
                let type_uuids: Vec<Uuid> = orphan_types
                    .iter()
                    .filter_map(|(id, _)| Uuid::parse_str(id).ok())
                    .collect();
                if !type_uuids.is_empty()
                    && vector_db
                        .has_collection("EntityType", "name")
                        .await
                        .unwrap_or(false)
                {
                    vector_db
                        .delete_points("EntityType", "name", &type_uuids)
                        .await
                        .map_err(|e| {
                            DeleteError::VectorCleanup(format!(
                                "Failed to delete orphan EntityType vector points: {e}"
                            ))
                        })?;
                }
            }
        }

        // Delete from graph DB
        graph_db.delete_nodes(&all_orphan_ids).await.map_err(|e| {
            DeleteError::GraphCleanup(format!("Failed to delete orphan graph nodes: {e}"))
        })?;

        let (edge_type_count, ew) = self.sweep_edge_type_points(&cascaded, unclaimed).await;
        warnings.extend(ew);

        Ok((entity_count, type_count, edge_type_count, warnings))
    }

    /// The `EdgeType` points of the texts `cascaded` that no ledger row claims
    /// (in `dataset_id` when given): the Hard sweep's ledger half of the
    /// check. The sweep runs after the delete removed its own rows, so every
    /// row left is a survivor. A failed lookup is returned as a warning: the
    /// sweep then keeps every point.
    async fn unclaimed_sweep_points(
        &self,
        dataset_id: Option<Uuid>,
        cascaded: &[String],
    ) -> Result<BTreeSet<Uuid>, String> {
        if cascaded.is_empty() {
            return Ok(BTreeSet::new());
        }
        let claimed = self
            .database
            .get_edge_retrieval_texts_claimed(dataset_id, cascaded)
            .await
            .map_err(|e| {
                let message = format!(
                    "Failed to read the ledger claims on the EdgeType texts of the edges of \
                     degree-one nodes: {e}; their EdgeType points were kept"
                );
                warn!("{message}");
                message
            })?;
        Ok(edge_type_points::unclaimed_points(cascaded, claimed))
    }

    /// Free the `EdgeType` points among `unclaimed` (the points of `cascaded`
    /// no ledger row claims) that no edge left in the graph uses, after the
    /// Hard sweep deleted its nodes. Returns how many points went, and the
    /// warnings: the graph delete is done, so nothing here fails the delete
    /// (as in Python's `_cleanup_orphaned_edge_types`).
    ///
    /// Only points known to exist are counted. When the existence probe
    /// failed, the points no edge uses are still deleted (a delete of an
    /// absent id is a no-op) but not counted, and a warning says so: some may
    /// never have been stored.
    async fn sweep_edge_type_points(
        &self,
        cascaded: &[String],
        unclaimed: BTreeSet<Uuid>,
    ) -> (usize, Vec<String>) {
        let unused = edge_type_points::points_no_edge_uses(
            self.graph_db.as_ref(),
            self.vector_db.as_ref(),
            cascaded,
            unclaimed,
        )
        .await;
        let mut warnings = unused.warnings;
        let points = unused.ids;
        let Some(vector_db) = &self.vector_db else {
            return (0, warnings);
        };
        if points.is_empty() {
            return (0, warnings);
        }
        match vector_db
            .delete_points(EDGE_TYPE_DATA_TYPE, EDGE_TYPE_FIELD, &points)
            .await
        {
            Ok(_) if unused.known_to_exist => (points.len(), warnings),
            Ok(_) => {
                let message = format!(
                    "Deleted up to {} orphan EdgeType vector points whose existence could not \
                     be checked; they are not counted in deleted_orphan_edge_types",
                    points.len()
                );
                warn!("{message}");
                warnings.push(message);
                (0, warnings)
            }
            Err(e) => {
                let message = format!(
                    "Failed to delete {} orphan EdgeType vector points: {e}",
                    points.len()
                );
                warn!("{message}");
                warnings.push(message);
                (0, warnings)
            }
        }
    }

    /// Count graph nodes and edges, vector points, and provenance rows the
    /// deletion of `targets.datasets_to_delete` would affect.
    async fn count_graph_vector_artifacts(
        &self,
        targets: &ResolvedDeleteTargets,
    ) -> Result<ArtifactCounts, DeleteError> {
        let mut graph_nodes = 0usize;
        let mut graph_edges = 0usize;
        let mut vector_points = 0usize;
        let mut prov_nodes = 0usize;
        let mut prov_edges = 0usize;
        let shared_store = self.dataset_storage.is_none();
        let mut shared_edges: Vec<GraphEdge> = Vec::new();

        for dataset in &targets.datasets_to_delete {
            let edges = self
                .database
                .get_edges_by_dataset(dataset.id)
                .await
                .map_err(|e| {
                    DeleteError::Runtime(format!(
                        "Failed to count provenance edges for dataset {}: {e}",
                        dataset.id
                    ))
                })?;

            prov_edges += edges.len();
            if shared_store {
                // Counted for the whole set below.
                prov_nodes += self.dataset_node_count(dataset.id).await?;
                shared_edges.extend(edges);
            } else {
                // Per-dataset storage: the dataset's points live in its own
                // store, which execution drops whole without probing it (see
                // `cleanup_dataset`).
                let nodes = self.dataset_node_rows(dataset.id).await?;
                prov_nodes += nodes.len();
                let (gn, vp) = ledger_artifact_counts(&nodes);
                graph_nodes += gn;
                graph_edges += graph_edge_count(&edges);
                vector_points += vp;
            }
        }

        if shared_store {
            // One shared store: only what no row outside the deleted datasets
            // claims goes (see `cleanup_dataset`). Taken over the whole set,
            // so a node or point only they share counts once, as the run (one
            // dataset after another) deletes it once, with the last of them.
            let dataset_ids: Vec<Uuid> = targets.datasets_to_delete.iter().map(|d| d.id).collect();
            let unique_nodes = self
                .database
                .get_unique_nodes_for_datasets(&dataset_ids)
                .await
                .map_err(|e| {
                    DeleteError::Runtime(format!("Failed to count unshared provenance nodes: {e}"))
                })?;
            let unique_edges = self
                .database
                .get_unique_edges_for_datasets(&dataset_ids)
                .await
                .map_err(|e| {
                    DeleteError::Runtime(format!("Failed to count unshared provenance edges: {e}"))
                })?;
            let (gn, vp) = ledger_node_counts(&unique_nodes);
            graph_nodes += gn;
            vector_points += vp;
            // The edges that leave the graph, and the `EdgeType` points they
            // free, as `cleanup_dataset` selects them.
            let leaving = triplet_edges(
                &shared_edges,
                &removed_edges(
                    &unique_edges,
                    &unique_nodes,
                    &ledger_tenants(targets.datasets_to_delete.iter()),
                ),
                &unique_nodes,
            );
            // No ledger claim query without the legacy collection (SDK-2041).
            let (edge_types_stored, _) =
                edge_type_points::edge_type_points_stored(self.vector_db.as_ref()).await;
            let edge_type_ids: Vec<Uuid> = if edge_types_stored {
                self.edge_type_ids_unclaimed_outside(&dataset_ids, &leaving, &[])
                    .await?
                    .0
                    .into_iter()
                    .collect()
            } else {
                Vec::new()
            };
            if self.graph_db.is_some() {
                graph_edges += self
                    .count_dataset_graph_edges(&targets.datasets_to_delete)
                    .await?;
            }
            vector_points +=
                edge_point_count(self.vector_db.as_ref(), &edge_type_ids, &leaving).await;
        }

        Ok(ArtifactCounts {
            graph_nodes,
            graph_edges,
            vector_points,
            provenance_nodes: prov_nodes,
            provenance_edges: prov_edges,
        })
    }

    /// The graph edges the shared-store cleanups of `datasets` report
    /// (`cleanup_dataset`), for the preview: the same selection per dataset,
    /// in the same order.
    ///
    /// The run removes each dataset's rows before it selects the next one's,
    /// so a dataset's selection is what no row outside it and the datasets
    /// before it claims: its rows among those the set up to it holds
    /// unclaimed. Each dataset counts the edges its own rows name, under its
    /// own tenant, as the run does; a set-wide selection would also count an
    /// edge whose row is one dataset's and whose deleted endpoint another's.
    async fn count_dataset_graph_edges(&self, datasets: &[Dataset]) -> Result<usize, DeleteError> {
        let mut count = 0usize;
        for (index, dataset) in datasets.iter().enumerate() {
            let prefix: Vec<Uuid> = datasets[..=index].iter().map(|d| d.id).collect();
            let edges = self
                .database
                .get_edges_by_dataset(dataset.id)
                .await
                .map_err(|e| {
                    DeleteError::Runtime(format!(
                        "Failed to count provenance edges for dataset {}: {e}",
                        dataset.id
                    ))
                })?;
            let in_dataset = |row_dataset: Uuid| row_dataset == dataset.id;
            let unique_nodes: Vec<GraphNode> = self
                .database
                .get_unique_nodes_for_datasets(&prefix)
                .await
                .map_err(|e| {
                    DeleteError::Runtime(format!("Failed to count unshared provenance nodes: {e}"))
                })?
                .into_iter()
                .filter(|node| in_dataset(node.dataset_id))
                .collect();
            let unique_edges: Vec<GraphEdge> = self
                .database
                .get_unique_edges_for_datasets(&prefix)
                .await
                .map_err(|e| {
                    DeleteError::Runtime(format!("Failed to count unshared provenance edges: {e}"))
                })?
                .into_iter()
                .filter(|edge| in_dataset(edge.dataset_id))
                .collect();
            let removed = removed_edges(
                &unique_edges,
                &unique_nodes,
                &ledger_tenants(std::iter::once(dataset)),
            );
            count += graph_edge_count(&triplet_edges(&edges, &removed, &unique_nodes));
        }
        Ok(count)
    }

    // ==================================================================
    // Target resolution
    // ==================================================================

    async fn compute_deletable_data_ids(
        &self,
        targets: &ResolvedDeleteTargets,
    ) -> Result<Vec<Uuid>, DeleteError> {
        let mut links_to_remove_per_data: HashMap<Uuid, usize> = HashMap::new();
        for (_, data_id) in &targets.links_to_detach {
            *links_to_remove_per_data.entry(*data_id).or_insert(0) += 1;
        }

        let mut deletable = Vec::new();
        for data_id in &targets.candidate_data_ids {
            let link_count = self
                .database
                .count_data_dataset_links(*data_id)
                .await
                .map_err(|error| {
                    DeleteError::Runtime(format!(
                        "Failed to count dataset links for data {data_id}: {error}"
                    ))
                })?;
            let to_remove = links_to_remove_per_data.get(data_id).copied().unwrap_or(0);
            if link_count <= to_remove {
                deletable.push(*data_id);
            }
        }

        Ok(deletable)
    }

    #[tracing::instrument(level = "debug", skip(self, request))]
    async fn resolve_targets(
        &self,
        request: &DeleteRequest,
    ) -> Result<ResolvedDeleteTargets, DeleteError> {
        match &request.scope {
            DeleteScope::Data {
                owner_id,
                data_id,
                dataset_name,
                delete_dataset_if_empty,
                tenant_id,
            } => {
                self.resolve_data_scope(
                    *owner_id,
                    *data_id,
                    dataset_name.as_deref(),
                    *tenant_id,
                    *delete_dataset_if_empty,
                )
                .await
            }
            DeleteScope::Dataset {
                owner_id,
                dataset_name,
                tenant_id,
            } => {
                self.resolve_dataset_scope(*owner_id, dataset_name, *tenant_id)
                    .await
            }
            DeleteScope::DataInDataset {
                dataset_id,
                data_id,
                delete_dataset_if_empty,
            } => {
                self.resolve_data_in_dataset_scope(*dataset_id, *data_id, *delete_dataset_if_empty)
                    .await
            }
            DeleteScope::DatasetById { dataset_id } => {
                let dataset = self.dataset_by_id(*dataset_id).await?;
                self.resolve_dataset_list(vec![dataset]).await
            }
            // `execute` / `preview` expand `User` per dataset (by id) first.
            DeleteScope::User { .. } => Err(DeleteError::Runtime(
                "DeleteScope::User is expanded per dataset before target resolution".to_string(),
            )),
            DeleteScope::All => self.resolve_all_scope().await,
        }
    }

    /// `DeleteScope::Data`: the item `data_id` of `owner_id`, in the dataset
    /// `dataset_name` resolved in `tenant_id` (strict), or — without a name —
    /// detached from every dataset the owner owns **in `tenant_id`**
    /// (`get_dataset_ids.py:34@37f788bd2`; Python has no dataset-less item
    /// delete, this Rust extension keeps the same tenant rule).
    #[tracing::instrument(level = "debug", skip(self))]
    async fn resolve_data_scope(
        &self,
        owner_id: Uuid,
        data_id: Uuid,
        dataset_name: Option<&str>,
        tenant_id: Option<Uuid>,
        delete_dataset_if_empty: bool,
    ) -> Result<ResolvedDeleteTargets, DeleteError> {
        // A named dataset is resolved before the ghost check, so a missing
        // Data row inside it can honour `delete_dataset_if_empty`.
        let named_dataset = match dataset_name {
            Some(dataset_name) => Some(
                self.dataset_by_name_in_tenant(owner_id, dataset_name, tenant_id)
                    .await?,
            ),
            None => None,
        };

        // In a named dataset, a pre-fork id resolves to the row it forked into.
        let data_id = match &named_dataset {
            Some(dataset) => self.resolve_data_id_in(dataset.id, data_id).await?,
            None => data_id,
        };

        let data = self.database.get_data(data_id).await.map_err(|error| {
            DeleteError::Runtime(format!("Failed to fetch data {data_id}: {error}"))
        })?;

        // Python behaviour (`datasets.py:253-273@37f788bd2`): when the Data
        // row is absent the caller may be using a custom graph model that
        // didn't go through the standard ingestion pipeline. In that case we
        // still attempt graph/vector cleanup using a minimal ghost targets
        // struct (candidate_data_ids set, no links to detach) and return
        // success rather than an error. With a named dataset, the dataset is
        // deleted too when the flag is set and it holds no data.
        let Some(data) = data else {
            tracing::warn!(
                data_id = %data_id,
                "Data row not found — assuming custom graph model; attempting orphan cleanup"
            );
            return match named_dataset {
                Some(dataset) => {
                    self.ghost_targets(dataset, data_id, delete_dataset_if_empty)
                        .await
                }
                None => Ok(ResolvedDeleteTargets {
                    datasets_to_delete: Vec::new(),
                    links_to_detach: Vec::new(),
                    candidate_data_ids: vec![data_id],
                }),
            };
        };

        if data.owner_id != owner_id {
            return Err(DeleteError::Validation(format!(
                "Data {data_id} does not belong to owner {owner_id}"
            )));
        }

        let mut links_to_detach = Vec::new();
        // Collect affected datasets (with their data items) so we can check
        // emptiness when `delete_dataset_if_empty` is set.
        let mut affected_datasets: Vec<(cognee_models::Dataset, Vec<cognee_models::Data>)> =
            Vec::new();

        if let Some(dataset) = named_dataset {
            let data_items = self
                .database
                .get_dataset_data(dataset.id)
                .await
                .map_err(|error| {
                    DeleteError::Runtime(format!(
                        "Failed to load data for dataset '{}': {}",
                        dataset.name, error
                    ))
                })?;

            if !data_items.iter().any(|item| item.id == data_id) {
                return Err(DeleteError::Validation(format!(
                    "Data {} is not attached to dataset '{}'",
                    data_id, dataset.name
                )));
            }

            links_to_detach.push((dataset.id, data_id));
            affected_datasets.push((dataset, data_items));
        } else {
            let datasets = self
                .database
                .list_datasets_for_data(data_id)
                .await
                .map_err(|error| {
                    DeleteError::Runtime(format!(
                        "Failed to list datasets for data {data_id}: {error}"
                    ))
                })?;

            for dataset in datasets {
                if dataset.owner_id == owner_id && dataset.tenant_id == tenant_id {
                    links_to_detach.push((dataset.id, data_id));
                    if delete_dataset_if_empty {
                        let data_items =
                            self.database
                                .get_dataset_data(dataset.id)
                                .await
                                .map_err(|error| {
                                    DeleteError::Runtime(format!(
                                        "Failed to load data for dataset '{}': {}",
                                        dataset.name, error
                                    ))
                                })?;
                        affected_datasets.push((dataset, data_items));
                    }
                }
            }

            if links_to_detach.is_empty() {
                return Err(DeleteError::Validation(format!(
                    "No dataset links found for data {data_id} and owner {owner_id}"
                )));
            }
        }

        // When the flag is set, check each affected dataset: if it currently
        // has exactly one data item and that item is the one being removed,
        // mark the dataset for deletion.
        let mut datasets_to_delete = Vec::new();
        if delete_dataset_if_empty {
            for (dataset, data_items) in affected_datasets {
                if data_items.len() == 1 && data_items[0].id == data_id {
                    datasets_to_delete.push(dataset);
                }
            }
        }

        Ok(ResolvedDeleteTargets {
            datasets_to_delete,
            links_to_detach,
            candidate_data_ids: vec![data_id],
        })
    }

    /// `data_id` resolved in `dataset_id` (exact id, else `legacy_id`); an id
    /// unknown in the dataset stays as given, so the missing-row handling of
    /// the callers still applies.
    async fn resolve_data_id_in(
        &self,
        dataset_id: Uuid,
        data_id: Uuid,
    ) -> Result<Uuid, DeleteError> {
        Ok(self
            .database
            .resolve_data_id(dataset_id, data_id)
            .await
            .map_err(|error| {
                DeleteError::Runtime(format!("Failed to resolve data {data_id}: {error}"))
            })?
            .unwrap_or(data_id))
    }

    /// The dataset `dataset_name` of `owner_id` in `tenant_id` (strict
    /// equality, `None` ⇔ tenant-less; `get_dataset_ids.py:29-34@37f788bd2`),
    /// or a validation error naming it.
    async fn dataset_by_name_in_tenant(
        &self,
        owner_id: Uuid,
        dataset_name: &str,
        tenant_id: Option<Uuid>,
    ) -> Result<Dataset, DeleteError> {
        self.database
            .get_dataset_by_name_in_tenant(dataset_name, owner_id, tenant_id)
            .await
            .map_err(|error| {
                DeleteError::Runtime(format!(
                    "Failed to resolve dataset '{dataset_name}': {error}"
                ))
            })?
            .ok_or_else(|| {
                DeleteError::Validation(format!(
                    "Dataset '{dataset_name}' was not found for owner {owner_id}"
                ))
            })
    }

    /// Targets for an item with no `Data` row inside `dataset`: Python
    /// `delete_data` finds no such item among the dataset's data, cleans up
    /// the graph for it, then deletes the dataset when it holds no data and
    /// `delete_dataset_if_empty` is set
    /// (`cognee/api/v1/datasets/datasets.py:253-273@37f788bd2`).
    ///
    /// The graph cleanup is a no-op in practice: with no link, `cleanup_data`
    /// never runs, and no Rust path writes provenance without a Data row.
    async fn ghost_targets(
        &self,
        dataset: Dataset,
        data_id: Uuid,
        delete_dataset_if_empty: bool,
    ) -> Result<ResolvedDeleteTargets, DeleteError> {
        let delete_dataset = delete_dataset_if_empty
            && self
                .database
                .get_dataset_data(dataset.id)
                .await
                .map_err(|error| {
                    DeleteError::Runtime(format!(
                        "Failed to load data for dataset '{}': {}",
                        dataset.name, error
                    ))
                })?
                .is_empty();
        Ok(ResolvedDeleteTargets {
            datasets_to_delete: if delete_dataset {
                vec![dataset]
            } else {
                Vec::new()
            },
            links_to_detach: Vec::new(),
            candidate_data_ids: vec![data_id],
        })
    }

    /// The dataset `dataset_id`, or a validation error naming it.
    async fn dataset_by_id(&self, dataset_id: Uuid) -> Result<Dataset, DeleteError> {
        self.database
            .get_dataset_by_id(dataset_id)
            .await
            .map_err(|error| {
                DeleteError::Runtime(format!("Failed to resolve dataset {dataset_id}: {error}"))
            })?
            .ok_or_else(|| DeleteError::Validation(format!("Dataset {dataset_id} was not found")))
    }

    /// Python `datasets.delete_data(dataset_id, data_id)`
    /// (`datasets.py:218-313` at f154b32): the dataset by id, the item looked up
    /// among *that dataset's* data, and only that link detached.
    ///
    /// A missing `Data` row is the custom-graph-model case and gets the same
    /// orphan cleanup as [`DeleteScope::Data`]; like Python, the dataset is
    /// then deleted when it holds no data and `delete_dataset_if_empty` is set
    /// (`datasets.py:259-273@37f788bd2`, see `ghost_targets`).
    ///
    /// An existing item that is not in the dataset is refused — a documented
    /// divergence until datasets get their own storage: Python returns success
    /// there after a graph cleanup inside that dataset's own databases, which
    /// cannot reach other datasets, but here the graph and vector stores are
    /// shared and the cleanup would reach every dataset the item belongs to.
    #[tracing::instrument(level = "debug", skip(self))]
    async fn resolve_data_in_dataset_scope(
        &self,
        dataset_id: Uuid,
        data_id: Uuid,
        delete_dataset_if_empty: bool,
    ) -> Result<ResolvedDeleteTargets, DeleteError> {
        let dataset = self.dataset_by_id(dataset_id).await?;
        // Every id ever issued keeps resolving: the exact id, else the
        // recorded original (`legacy_id`) of a row forked from a shared one.
        let data_id = self.resolve_data_id_in(dataset.id, data_id).await?;
        let data = self.database.get_data(data_id).await.map_err(|error| {
            DeleteError::Runtime(format!("Failed to fetch data {data_id}: {error}"))
        })?;
        if data.is_none() {
            tracing::warn!(
                data_id = %data_id,
                "Data row not found — assuming custom graph model; attempting orphan cleanup"
            );
            return self
                .ghost_targets(dataset, data_id, delete_dataset_if_empty)
                .await;
        }

        let data_items = self
            .database
            .get_dataset_data(dataset.id)
            .await
            .map_err(|error| {
                DeleteError::Runtime(format!(
                    "Failed to load data for dataset '{}': {}",
                    dataset.name, error
                ))
            })?;
        if !data_items.iter().any(|item| item.id == data_id) {
            return Err(DeleteError::Validation(format!(
                "Data {} is not attached to dataset '{}'",
                data_id, dataset.name
            )));
        }

        let last_item = data_items.len() == 1;
        Ok(ResolvedDeleteTargets {
            datasets_to_delete: if delete_dataset_if_empty && last_item {
                vec![dataset.clone()]
            } else {
                Vec::new()
            },
            links_to_detach: vec![(dataset.id, data_id)],
            candidate_data_ids: vec![data_id],
        })
    }

    #[tracing::instrument(level = "debug", skip(self))]
    async fn resolve_dataset_scope(
        &self,
        owner_id: Uuid,
        dataset_name: &str,
        tenant_id: Option<Uuid>,
    ) -> Result<ResolvedDeleteTargets, DeleteError> {
        let dataset = self
            .dataset_by_name_in_tenant(owner_id, dataset_name, tenant_id)
            .await?;
        self.resolve_dataset_list(vec![dataset]).await
    }

    #[tracing::instrument(level = "debug", skip(self))]
    async fn resolve_all_scope(&self) -> Result<ResolvedDeleteTargets, DeleteError> {
        let datasets =
            self.database.list_datasets().await.map_err(|error| {
                DeleteError::Runtime(format!("Failed to list datasets: {error}"))
            })?;

        self.resolve_dataset_list(datasets).await
    }

    async fn resolve_dataset_list(
        &self,
        datasets: Vec<Dataset>,
    ) -> Result<ResolvedDeleteTargets, DeleteError> {
        let mut links_to_detach = Vec::new();
        let mut candidate_data_ids = HashSet::new();

        for dataset in &datasets {
            let data_items = self
                .database
                .get_dataset_data(dataset.id)
                .await
                .map_err(|error| {
                    DeleteError::Runtime(format!(
                        "Failed to load data for dataset '{}': {}",
                        dataset.name, error
                    ))
                })?;

            for data in data_items {
                links_to_detach.push((dataset.id, data.id));
                candidate_data_ids.insert(data.id);
            }
        }

        Ok(ResolvedDeleteTargets {
            datasets_to_delete: datasets,
            links_to_detach,
            candidate_data_ids: candidate_data_ids.into_iter().collect(),
        })
    }

    async fn count_data_that_would_be_deleted(
        &self,
        candidate_data_ids: &[Uuid],
        links_to_detach: &[(Uuid, Uuid)],
    ) -> Result<usize, DeleteError> {
        let mut links_to_remove_per_data: HashMap<Uuid, usize> = HashMap::new();
        for (_, data_id) in links_to_detach {
            *links_to_remove_per_data.entry(*data_id).or_insert(0) += 1;
        }

        let mut count = 0usize;
        for data_id in candidate_data_ids {
            let link_count = self
                .database
                .count_data_dataset_links(*data_id)
                .await
                .map_err(|error| {
                    DeleteError::Runtime(format!(
                        "Failed to count dataset links for data {data_id}: {error}"
                    ))
                })?;
            let to_remove = links_to_remove_per_data.get(data_id).copied().unwrap_or(0);
            if link_count <= to_remove {
                count += 1;
            }
        }

        Ok(count)
    }
}

// ---------------------------------------------------------------------------
// Artifact deletion, shared by the dataset/data delete paths and the run sweep
// ---------------------------------------------------------------------------

/// The distinct graph node ids of the provenance node rows `nodes`: what
/// [`delete_graph_artifacts`] deletes.
pub(crate) fn graph_node_ids(nodes: &[GraphNode]) -> Vec<String> {
    nodes
        .iter()
        .map(|node| node.slug.to_string())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

/// Delete nodes from the graph DB based on provenance node slugs.
/// Returns `(count, warnings)`.
pub(crate) async fn delete_graph_artifacts(
    graph_db: Option<&Arc<dyn GraphDBTrait>>,
    nodes: &[GraphNode],
) -> Result<(usize, Vec<String>), DeleteError> {
    let mut warnings = Vec::new();

    if let Some(graph_db) = graph_db {
        let node_ids: Vec<String> = nodes
            .iter()
            .map(|n| n.slug.to_string())
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();

        if !node_ids.is_empty() {
            graph_db.delete_nodes(&node_ids).await.map_err(|e| {
                DeleteError::GraphCleanup(format!(
                    "Failed to delete {} graph nodes: {e}",
                    node_ids.len()
                ))
            })?;
        }

        Ok((node_ids.len(), warnings))
    } else {
        if !nodes.is_empty() {
            warnings
                .push("Graph DB not configured; graph artifacts were not cleaned up.".to_string());
        }
        Ok((0, warnings))
    }
}

/// The tenants a ledger row of `datasets` can have been written under: none,
/// or a dataset's own. The tenant is folded into a row's id but not stored in
/// the row, so [`written_per_document`] tries each.
pub(crate) fn ledger_tenants<'a>(
    datasets: impl IntoIterator<Item = &'a Dataset>,
) -> Vec<Option<Uuid>> {
    let mut tenants = vec![None];
    for dataset in datasets {
        if dataset.tenant_id.is_some() && !tenants.contains(&dataset.tenant_id) {
            tenants.push(dataset.tenant_id);
        }
    }
    tenants
}

/// Whether `edge` is a row cognify writes per producing document: a real
/// `data_id`, folded into the row's id (`provenance_ids::provenance_edge_id`),
/// on an edge that is not an ontology edge ([`is_ontology_edge_row`]).
///
/// Only such a row says *who* still holds an edge: every document that
/// produced the edge has one, so when the last of them goes, nothing else
/// does. Other rows do not: Python's `upsert_edges` keys its row on the edge
/// alone and keeps the first writer's (`on_conflict_do_nothing`), Rust before
/// per-producer rows kept one row per edge too, and a nil row names no
/// document. A delete removes such an edge only with an endpoint, never
/// directly, and so never takes an edge another document still declares
/// without a row of its own (SDK-1694 O6 review).
///
/// The price, a deliberate difference from Python's graph-provenance delete
/// (SDK-1565): on a store holding such rows — nil-`data_id` rows,
/// Python-written rows, Rust rows from before per-document ids — an edge only
/// the deleted owner produced stays while both its endpoints do, until a later
/// delete takes one of them. Removing it would risk an edge another document
/// still states; leaving it is what every delete did before O6.
///
/// # Ontology edges are never per-document here (SDK-1565 S4)
///
/// A row of an ontology edge (`ontology_valid` true in its attributes) is
/// left to its endpoints, although cognify has written it per looking-up
/// document since SDK-1694 O5a: its shape cannot tell it from the one row a
/// store written before O5a holds. Before O5a no producer set covered an
/// ontology edge, so its first write took the both-endpoints-agree heuristic
/// (`entity_data_map`): a real `data_id` — keyed per document, like the rows
/// above — whenever both endpoints were stamped by one document, and every
/// later document whose ontology lookup produced the edge again got *no* row
/// (`split_existing_edges` dropped an existing edge no chunk produced). On
/// such a store, deleting that first document would match its row here and
/// remove an edge the later documents still produce. So an ontology edge
/// stays until an endpoint goes, on every store: on one written since O5a,
/// an edge only the deleted document's lookup produced outlives it while both
/// endpoints stay — over-retention, never the loss of another document's edge.
/// (Python attaches a source ref per looking-up document and removes the edge
/// with the last.)
///
/// One shape stays out of reach: before O5a, an edge a document *extracted*
/// and a later document only produced through its ontology lookup has the
/// extracting document's row alone, and that row does not say ontology. A
/// delete of the extracting document removes it.
///
/// # Tenants
///
/// A row's tenant is folded into its id but not stored, so the candidate
/// `tenants` ([`ledger_tenants`]) are tried in turn. A row written under any
/// other tenant does not match and its edge stays;
/// [`foreign_tenant_edges_warning`] reports it.
pub(crate) fn written_per_document(edge: &GraphEdge, tenants: &[Option<Uuid>]) -> bool {
    !edge.data_id.is_nil()
        && !is_ontology_edge_row(edge)
        && tenants.iter().any(|tenant| {
            cognee_database::provenance_ids::provenance_edge_id(
                *tenant,
                edge.user_id,
                edge.dataset_id,
                edge.data_id,
                edge.source_node_id,
                &edge.relationship_name,
                edge.destination_node_id,
            ) == edge.id
        })
}

/// Whether `edge` is the row of an ontology edge: `ontology_valid` true in
/// its attributes. Cognify records `"true"` in the ledger row of an edge an
/// ontology lookup brought in, and nothing on an extracted one; the graph
/// edge itself carries no such key, as in Python (SDK-1046). Rows written
/// before SDK-1046 copied the edge's properties, which then held
/// `ontology_valid` `"true"` or `"false"`, so they read the same. See
/// [`written_per_document`].
fn is_ontology_edge_row(edge: &GraphEdge) -> bool {
    edge.attributes
        .as_ref()
        .and_then(|attributes| attributes.get("ontology_valid"))
        .is_some_and(|valid| match valid {
            serde_json::Value::Bool(valid) => *valid,
            serde_json::Value::String(valid) => valid.eq_ignore_ascii_case("true"),
            _ => false,
        })
}

/// Whether `edge` is keyed on the edge alone, under one of `tenants`: Python's
/// `upsert_edges` id (`provenance_ids::per_edge_provenance_edge_id`), which
/// Rust wrote too before per-document ids. Such a row is expected not to be
/// per-document ([`written_per_document`]).
fn written_per_edge(edge: &GraphEdge, tenants: &[Option<Uuid>]) -> bool {
    tenants.iter().any(|tenant| {
        cognee_database::provenance_ids::per_edge_provenance_edge_id(
            *tenant,
            edge.user_id,
            edge.dataset_id,
            edge.source_node_id,
            &edge.relationship_name,
            edge.destination_node_id,
        ) == edge.id
    })
}

/// The warning for the edges among `edges` (rows no surviving owner claims)
/// that stay in the graph because their rows match no candidate tenant, or
/// `None` when there are none (SDK-1565 S4).
///
/// Such a row names a document (a real `data_id`) but its id is neither the
/// per-document key nor the per-edge key under any of `tenants` — none, or a
/// dataset's own ([`ledger_tenants`]): it was written under another tenant,
/// which the row does not store. [`removed_edges`] cannot treat it as
/// per-document, so its edge stays until a delete takes an endpoint. Counted
/// once per graph edge, and only for an edge nothing else removes: one with
/// an endpoint among `deleted_nodes`, or with another per-document row, goes
/// anyway. Ontology rows are left out: their edges stay by design.
pub(crate) fn foreign_tenant_edges_warning(
    edges: &[GraphEdge],
    deleted_nodes: &[GraphNode],
    tenants: &[Option<Uuid>],
) -> Option<String> {
    let removed: BTreeSet<cognee_graph::EdgeKey> = removed_edges(edges, deleted_nodes, tenants)
        .iter()
        .map(graph_edge_key)
        .collect();
    let kept: BTreeSet<cognee_graph::EdgeKey> = edges
        .iter()
        .filter(|edge| {
            !edge.data_id.is_nil()
                && !is_ontology_edge_row(edge)
                && !written_per_document(edge, tenants)
                && !written_per_edge(edge, tenants)
        })
        .map(graph_edge_key)
        .filter(|key| !removed.contains(key))
        .collect();
    if kept.is_empty() {
        return None;
    }
    Some(format!(
        "{} graph edge(s) no remaining document holds were kept: their ledger rows were \
         written under a tenant other than the dataset's (a row does not record its tenant), \
         so their ids match neither the per-document nor the per-edge key the delete removes \
         an edge by. Each stays until a delete removes one of its endpoints.",
        kept.len()
    ))
}

/// The rows among `edges` (rows no surviving owner claims) whose edge leaves
/// the graph with the delete: those with an endpoint among `deleted_nodes`,
/// and the per-document rows ([`written_per_document`]), whose edge
/// [`delete_unowned_edges`] removes although both endpoints stay. Their
/// `EdgeType` texts and legacy `Triplet_text` points are what the delete may
/// free; an edge that stays in the graph keeps both.
pub(crate) fn removed_edges(
    edges: &[GraphEdge],
    deleted_nodes: &[GraphNode],
    tenants: &[Option<Uuid>],
) -> Vec<GraphEdge> {
    let deleted: HashSet<Uuid> = deleted_nodes.iter().map(|node| node.slug).collect();
    edges
        .iter()
        .filter(|edge| {
            deleted.contains(&edge.source_node_id)
                || deleted.contains(&edge.destination_node_id)
                || written_per_document(edge, tenants)
        })
        .cloned()
        .collect()
}

/// Remove from the graph the edges among `removed` (see [`removed_edges`])
/// whose endpoints both survive the delete, and return the warnings.
///
/// Port of the edge half of Python's graph-provenance delete
/// (`provenance_delete_planner.execute_source_ref_removal`): an edge whose
/// last source ref goes is deleted with `delete_edge_triples`, whether or not
/// its endpoints stay. Rust's per-document ledger rows play the source refs'
/// part (SDK-1694 O6): an entity's `is_a` edge to a type another document
/// still declares goes with the last document that declared that pair, and a
/// semantic edge between two entities other documents keep goes with the last
/// document that produced it. An edge with a deleted endpoint is gone with
/// it already.
///
/// Only per-document rows ([`written_per_document`]) remove an edge here; an
/// edge known only from older rows (nil `data_id`, Python-written, pre-O6)
/// stays until an endpoint goes (SDK-1565). It relies on the trait's working
/// default when a backend has no `delete_edge_triples` of its own, where
/// Python's default raises.
pub(crate) async fn delete_unowned_edges(
    graph_db: Option<&Arc<dyn GraphDBTrait>>,
    removed: &[GraphEdge],
    deleted_nodes: &[GraphNode],
) -> Result<Vec<String>, DeleteError> {
    let deleted: HashSet<Uuid> = deleted_nodes.iter().map(|node| node.slug).collect();
    let keys: Vec<cognee_graph::EdgeKey> = removed
        .iter()
        .filter(|edge| {
            !deleted.contains(&edge.source_node_id) && !deleted.contains(&edge.destination_node_id)
        })
        .map(graph_edge_key)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    if keys.is_empty() {
        return Ok(Vec::new());
    }
    match graph_db {
        Some(graph_db) => {
            graph_db.delete_edge_triples(&keys).await.map_err(|e| {
                DeleteError::GraphCleanup(format!(
                    "Failed to delete {} graph edges no document holds: {e}",
                    keys.len()
                ))
            })?;
            Ok(Vec::new())
        }
        None => Ok(vec![
            "Graph DB not configured; edges no document holds were not removed.".to_string(),
        ]),
    }
}

/// The graph's key of the edge a ledger row names: `(source, target,
/// relationship)`, as [`GraphDBTrait::delete_edge_triples`] takes it.
pub(crate) fn graph_edge_key(edge: &GraphEdge) -> cognee_graph::EdgeKey {
    (
        edge.source_node_id.to_string(),
        edge.destination_node_id.to_string(),
        // The graph keys an edge on its relationship name; a row keys a
        // `contains` (and a semantic) edge on its text and keeps the name as
        // the label.
        edge.label
            .clone()
            .unwrap_or_else(|| edge.relationship_name.clone()),
    )
}

/// How many distinct graph edges ([`graph_edge_key`]) the ledger rows
/// `edges` name: several rows (one per producing document or dataset) can
/// stand for one graph edge. What a delete reports as
/// [`DeleteResult::deleted_graph_edges`] and previews as
/// [`DeletePreview::graph_edges_to_delete`].
pub(crate) fn graph_edge_count(edges: &[GraphEdge]) -> usize {
    edges
        .iter()
        .map(graph_edge_key)
        .collect::<BTreeSet<_>>()
        .len()
}

/// What a data-scoped delete selects from the ledger for one
/// `(data_id, dataset_id)` pair ([`DeleteService::data_item_selection`]).
struct DataItemSelection {
    /// The item's node rows no other owner claims: their nodes go.
    nodes: Vec<GraphNode>,
    /// Of the item's edge rows no other owner claims, those whose edge leaves
    /// the graph ([`removed_edges`]).
    edges: Vec<GraphEdge>,
    /// How many edge rows no other owner claims were selected, before the
    /// [`removed_edges`] filter.
    selected_edges: usize,
    /// The legacy nil-`data_id` structural rows attributed to the item.
    structural_edges: Vec<GraphEdge>,
    /// [`foreign_tenant_edges_warning`] for the item's unclaimed rows.
    foreign_tenant_warning: Option<String>,
}

impl DataItemSelection {
    /// The rows whose edge leaves the graph: [`Self::edges`] and the
    /// structural rows with an endpoint among [`Self::nodes`].
    fn graph_edges(&self) -> Vec<GraphEdge> {
        triplet_edges(&self.structural_edges, &self.edges, &self.nodes)
    }
}

/// The distinct non-empty `EdgeType` retrieval texts of `edges`, sorted: the
/// candidates a delete weighs against the rows that survive it.
fn retrieval_text_candidates<'a>(edges: impl IntoIterator<Item = &'a GraphEdge>) -> Vec<String> {
    edges
        .into_iter()
        .map(edge_retrieval_text)
        .filter(|text| !text.is_empty())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

/// The edge rows whose legacy `Triplet_text` point a delete removes: those no
/// other owner's row names (`unique_edges`), and those of `edges` with an
/// endpoint the delete takes out of the graph (`deleted_nodes`),
/// deduplicated. Used by the shared-store dataset delete and by the
/// data-scoped delete (whose `edges` are its structural rows).
///
/// The point is one-to-one with an edge (source, text, target), and the graph
/// loses an edge only with one of its endpoints. The second set is needed
/// because a structural row's `slug` is keyed on its relationship text alone
/// (`edge_slug`, Python's `generate_edge_id`): every dataset's `is_part_of`
/// rows share one slug, so slug exclusivity never selects a dataset's own
/// chunk-to-document edge while another dataset exists. An edge whose
/// endpoints both survive and whose slug another dataset names keeps its
/// point: it is still in the graph.
fn triplet_edges(
    edges: &[GraphEdge],
    unique_edges: &[GraphEdge],
    deleted_nodes: &[GraphNode],
) -> Vec<GraphEdge> {
    let deleted: HashSet<Uuid> = deleted_nodes.iter().map(|node| node.slug).collect();
    let mut seen = HashSet::new();
    unique_edges
        .iter()
        .chain(edges.iter().filter(|edge| {
            deleted.contains(&edge.source_node_id) || deleted.contains(&edge.destination_node_id)
        }))
        .filter(|edge| seen.insert(edge.id))
        .cloned()
        .collect()
}

/// The graph nodes and vector points the ledger rows of a dataset under
/// per-dataset storage account for: what its delete reports, previewed or
/// executed. Its own databases are dropped whole and cannot be probed from
/// here, so only the ledger's node points count: edges are no longer embedded
/// (SDK-2041), so no `EdgeType` point of an edge counts, and no legacy
/// `Triplet_text` point does (a store written before then may hold some; they
/// go with the store, uncounted).
fn ledger_artifact_counts(nodes: &[GraphNode]) -> (usize, usize) {
    ledger_node_counts(nodes)
}

/// The graph nodes (unique slugs) and the node vector points (one per
/// collection and slug) the ledger `nodes` account for. Several rows can name
/// one slug (one per data item or dataset that produced it); they stand for
/// one node and one point per indexed field.
fn ledger_node_counts(nodes: &[GraphNode]) -> (usize, usize) {
    let unique_slugs: HashSet<Uuid> = nodes.iter().map(|n| n.slug).collect();
    let node_points: HashSet<(&str, String, Uuid)> = nodes
        .iter()
        .flat_map(|node| {
            parse_indexed_fields(&node.indexed_fields)
                .into_iter()
                .map(move |field| (node.node_type.as_str(), field, node.slug))
        })
        .collect();
    (unique_slugs.len(), node_points.len())
}

/// The `EdgeType_relationship_name` points among `edge_type_ids` and the
/// legacy `Triplet_text` points of `triplet_edges` that a shared-store delete
/// removes.
///
/// With a `store`, a point counts only when it exists, once however many
/// edges name it ([`existing_vector_ids`], [`existing_triplet_vector_ids`]):
/// what the run deletes. A failed probe counts none and logs a warning; the
/// preview stays available, while the run then fails on `EdgeType` and skips
/// `Triplet_text` (best-effort, as in Python). With no vector store
/// configured, the distinct `EdgeType` ids count and no `Triplet_text` point.
async fn edge_point_count(
    store: Option<&Arc<dyn VectorDB>>,
    edge_type_ids: &[Uuid],
    triplet_edges: &[GraphEdge],
) -> usize {
    let edge_type_ids: BTreeSet<Uuid> = edge_type_ids.iter().copied().collect();
    let Some(vector_db) = store else {
        return edge_type_ids.len();
    };
    let edge_type_points = match existing_vector_ids(
        vector_db,
        EDGE_TYPE_DATA_TYPE,
        EDGE_TYPE_FIELD,
        edge_type_ids,
    )
    .await
    {
        Ok(ids) => ids.len(),
        Err(error) => {
            warn!("{error}; counting no EdgeType points");
            0
        }
    };
    // Cognify no longer writes `Triplet_text` points (SDK-1115), so most
    // edges have none.
    let triplet_points = match existing_triplet_vector_ids(vector_db, triplet_edges).await {
        Ok(ids) => ids.len(),
        Err(error) => {
            warn!("{error}; counting no legacy Triplet_text points");
            0
        }
    };
    edge_type_points + triplet_points
}

/// The legacy `Triplet_text` point ids of `edges` that exist in `vector_db`,
/// without duplicates.
///
/// Cognify stopped writing `Triplet_text` (SDK-1115), as Python did, but a
/// store built before then may still hold it, so deleting an edge still drops
/// its point (Python `delete_from_graph_and_vector.py:99-113`,
/// `provenance_delete_planner.py:113-122`). Only the points found here are
/// deleted and counted, so neither the preview nor the run reports a point
/// that was never written. A missing collection has none.
///
/// The error is a message, not a [`DeleteError`]: the legacy cleanup is
/// best-effort, as Python's is (it swallows any `Triplet_text` failure), so
/// callers degrade it to a warning instead of failing the delete.
async fn existing_triplet_vector_ids(
    vector_db: &Arc<dyn VectorDB>,
    edges: &[GraphEdge],
) -> Result<Vec<Uuid>, String> {
    let candidates: BTreeSet<Uuid> = edges.iter().map(triplet_vector_id).collect();
    existing_vector_ids(vector_db, TRIPLET_DATA_TYPE, TRIPLET_FIELD, candidates).await
}

/// The members of `candidates` that exist as points of `data_type_field`.
/// A missing collection has none. One probe, no duplicates.
async fn existing_vector_ids(
    vector_db: &Arc<dyn VectorDB>,
    data_type: &str,
    field_name: &str,
    candidates: BTreeSet<Uuid>,
) -> Result<Vec<Uuid>, String> {
    if candidates.is_empty() {
        return Ok(Vec::new());
    }
    let exists = vector_db
        .has_collection(data_type, field_name)
        .await
        .map_err(|e| format!("Failed to check vector collection {data_type}_{field_name}: {e}"))?;
    if !exists {
        return Ok(Vec::new());
    }
    let candidates: Vec<Uuid> = candidates.into_iter().collect();
    let found = vector_db
        .retrieve(data_type, field_name, &candidates)
        .await
        .map_err(|e| format!("Failed to look up vector points in {data_type}_{field_name}: {e}"))?;
    let found: BTreeSet<Uuid> = found.into_iter().map(|result| result.id).collect();
    Ok(found.into_iter().collect())
}

/// Delete vector points based on provenance nodes and edges.
/// Returns `(count, warnings)`.
///
/// `edges` drives the legacy `Triplet_text` points, whose id is one-to-one
/// with the edge (source, text, target); only the points that exist are
/// deleted and counted ([`existing_triplet_vector_ids`]). The
/// `EdgeType_relationship_name` points are passed in separately as
/// `edge_type_ids`, because their id is *many*-to-one over edges: deciding
/// which of them a caller may delete needs an exclusivity check over the
/// retrieval text, which is the caller's to make. `edge_type_ids_exist`
/// says the caller already found every one of them stored (see
/// `UnusedPoints::known_to_exist`), so they are deleted without probing the
/// store again; otherwise only the ones a probe finds are.
pub(crate) async fn delete_vector_artifacts(
    vector_db: Option<&Arc<dyn VectorDB>>,
    nodes: &[GraphNode],
    edges: &[GraphEdge],
    edge_type_ids: &[Uuid],
    edge_type_ids_exist: bool,
) -> Result<(usize, Vec<String>), DeleteError> {
    let mut warnings = Vec::new();
    let mut total_deleted = 0usize;

    if let Some(vector_db) = vector_db {
        // Group nodes by (node_type, field_name) for batched deletion. A set,
        // because several ledger rows can name one slug.
        let mut by_collection: HashMap<(String, String), BTreeSet<Uuid>> = HashMap::new();

        for node in nodes {
            let fields = parse_indexed_fields(&node.indexed_fields);
            for field_name in fields {
                by_collection
                    .entry((node.node_type.clone(), field_name))
                    .or_default()
                    .insert(node.slug);
            }
        }

        // Edges contribute to EdgeType_relationship_name and, for legacy
        // stores, Triplet_text.
        // Only the points that exist are deleted and counted, once each. The
        // caller already probed them when `edge_type_ids_exist` is set
        // (`points_no_edge_uses` answered), so they are not probed twice
        // (SDK-2041).
        let edge_type_candidates: BTreeSet<Uuid> = edge_type_ids.iter().copied().collect();
        let existing_edge_type_ids: Vec<Uuid> = if edge_type_ids_exist {
            edge_type_candidates.into_iter().collect()
        } else {
            existing_vector_ids(
                vector_db,
                EDGE_TYPE_DATA_TYPE,
                EDGE_TYPE_FIELD,
                edge_type_candidates,
            )
            .await
            .map_err(DeleteError::VectorCleanup)?
        };
        if !existing_edge_type_ids.is_empty() {
            by_collection
                .entry((EDGE_TYPE_DATA_TYPE.to_string(), EDGE_TYPE_FIELD.to_string()))
                .or_default()
                .extend(existing_edge_type_ids);
        }

        // Best-effort, as in Python: a failed probe or delete of the legacy
        // collection is a warning, never a failed delete.
        let triplet_ids = match existing_triplet_vector_ids(vector_db, edges).await {
            Ok(ids) => ids,
            Err(error) => {
                warnings.push(format!(
                    "{error}; legacy Triplet_text points were not cleaned up"
                ));
                Vec::new()
            }
        };
        if !triplet_ids.is_empty() {
            by_collection
                .entry((TRIPLET_DATA_TYPE.to_string(), TRIPLET_FIELD.to_string()))
                .or_default()
                .extend(triplet_ids);
        }

        for ((data_type, field_name), ids) in &by_collection {
            if ids.is_empty() {
                continue;
            }

            let exists = vector_db
                .has_collection(data_type, field_name)
                .await
                .map_err(|e| {
                    DeleteError::VectorCleanup(format!(
                        "Failed to check vector collection {data_type}_{field_name}: {e}"
                    ))
                })?;

            if exists {
                let ids: Vec<Uuid> = ids.iter().copied().collect();
                let deleted = vector_db.delete_points(data_type, field_name, &ids).await;
                match deleted {
                    Ok(_) => total_deleted += ids.len(),
                    Err(e) if data_type == TRIPLET_DATA_TYPE && field_name == TRIPLET_FIELD => {
                        warnings.push(format!(
                            "Failed to delete vector points from {data_type}_{field_name}: {e}; \
                             legacy Triplet_text points were not cleaned up"
                        ));
                    }
                    Err(e) => {
                        return Err(DeleteError::VectorCleanup(format!(
                            "Failed to delete vector points from {data_type}_{field_name}: {e}"
                        )));
                    }
                }
            }
        }

        Ok((total_deleted, warnings))
    } else {
        if !nodes.is_empty() || !edges.is_empty() {
            warnings.push(
                "Vector DB not configured; vector artifacts were not cleaned up.".to_string(),
            );
        }
        Ok((0, warnings))
    }
}

/// Parse the `indexed_fields` JSON value into a list of field names.
///
/// The `indexed_fields` column is a JSON array of field names (e.g., `["text"]`,
/// `["name"]`). If it is not a JSON array, returns an empty list.
fn parse_indexed_fields(value: &serde_json::Value) -> Vec<String> {
    match value {
        serde_json::Value::Array(arr) => arr
            .iter()
            .filter_map(|v| v.as_str().map(|s| s.to_string()))
            .collect(),
        _ => {
            warn!(
                "indexed_fields is not a JSON array: {:?}; skipping vector cleanup for this node",
                value
            );
            vec![]
        }
    }
}

/// The `EdgeType` retrieval texts the graph edges of `rows` carry, for the
/// rows that record no `edge_text` of their own (SDK-1565 review).
///
/// Cognify stamps the default `edge_text` only on an edge it creates: a
/// document that finds the edge already in the graph writes a row without
/// one, which names the bare relationship text while the edge and its
/// `EdgeType` point carry the creator's sentence. When such a row is the
/// edge's last, the row's text alone would leave the point behind. Python
/// takes the text from the edge itself (`_cleanup_orphaned_edge_types` reads
/// the edge snapshot's `edge_text`), so the delete reads the graph edge here,
/// before it goes: one `get_edges` per distinct source node.
///
/// Best-effort, like Python's cleanup: a failed read logs a warning and adds
/// nothing, so the point is kept rather than the delete failed.
pub(crate) async fn graph_retrieval_texts(
    graph_db: Option<&Arc<dyn GraphDBTrait>>,
    rows: &[GraphEdge],
) -> Vec<String> {
    let Some(graph_db) = graph_db else {
        return Vec::new();
    };
    let mut wanted: HashMap<String, HashSet<(String, String)>> = HashMap::new();
    for row in rows.iter().filter(|row| !records_edge_text(row)) {
        let (source, target, relationship) = graph_edge_key(row);
        wanted
            .entry(source)
            .or_default()
            .insert((target, relationship));
    }
    let mut texts = BTreeSet::new();
    for (source, targets) in wanted {
        let edges = match graph_db.get_edges(&source).await {
            Ok(edges) => edges,
            Err(error) => {
                warn!(
                    source = %source,
                    "Failed to read the graph edges of a deleted row for their EdgeType text: {error}"
                );
                continue;
            }
        };
        for (edge_source, target, relationship, properties) in edges {
            if edge_source != source || !targets.contains(&(target, relationship.clone())) {
                continue;
            }
            let text = cognee_graph::stored_edge_retrieval_text(&relationship, &properties);
            if !text.is_empty() {
                texts.insert(text);
            }
        }
    }
    texts.into_iter().collect()
}

/// Whether the ledger row `edge` records a nonblank `edge_text` attribute.
fn records_edge_text(edge: &GraphEdge) -> bool {
    edge.attributes
        .as_ref()
        .and_then(|attributes| attributes.get("edge_text"))
        .and_then(serde_json::Value::as_str)
        .is_some_and(|text| !text.trim().is_empty())
}

/// The text cognify keyed this edge's `EdgeType` DataPoint on: the nonblank
/// `edge_text` attribute, else the nonblank relationship name. Empty when the
/// edge has neither, in which case no `EdgeType` was written.
///
/// The produced text has to match cognify's byte for byte, not merely in
/// spirit — cognify turns it into the point id with
/// `EdgeType::new_deterministic(text, dataset_id)`, whose id half is a uuid5
/// hash of the text alone, so any difference yields a different UUID and the
/// delete silently misses.
///
/// `EdgeType::retrieval_text` lives in `cognee-models` precisely so the writing
/// and deleting lanes can share this derivation instead of restating it.
pub(crate) fn edge_retrieval_text(edge: &GraphEdge) -> String {
    let edge_text = edge
        .attributes
        .as_ref()
        .and_then(|attributes| attributes.get("edge_text"))
        .and_then(serde_json::Value::as_str);

    EdgeType::retrieval_text(edge_text, &edge.relationship_name)
}

fn triplet_vector_id(edge: &GraphEdge) -> Uuid {
    Triplet::new(
        edge.source_node_id,
        edge.destination_node_id,
        edge.relationship_name.clone(),
        String::new(),
    )
    .id
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code — panics are acceptable failures"
)]
mod tests {
    use super::*;
    use cognee_database::{connect, initialize, ops};
    use cognee_graph::MockGraphDB;
    use cognee_models::{Data, Dataset};
    use cognee_storage::MockStorage;

    /// `edge` keyed as cognify keys a per-document row (its id folds its
    /// `data_id`): only such a row lets a delete free an edge whose endpoints
    /// both stay (SDK-1694 O6 review). A nil row is left as it is.
    fn per_document_row(mut edge: GraphEdge) -> GraphEdge {
        if !edge.data_id.is_nil() {
            edge.id = cognee_database::provenance_ids::provenance_edge_id(
                None,
                edge.user_id,
                edge.dataset_id,
                edge.data_id,
                edge.source_node_id,
                &edge.relationship_name,
                edge.destination_node_id,
            );
        }
        edge
    }

    #[test]
    fn a_forget_row_is_a_change_record() {
        assert!(CHANGE_RECORD_PIPELINE_NAMES.contains(&FORGET_PIPELINE_NAME));
    }
    use cognee_vector::MockVectorDB;

    // ------------------------------------------------------------------
    // Test helpers
    // ------------------------------------------------------------------

    async fn make_service() -> (
        DeleteService,
        Arc<MockStorage>,
        Arc<cognee_database::DatabaseConnection>,
    ) {
        let db = connect("sqlite::memory:").await.unwrap();
        initialize(&db).await.unwrap();
        let db = Arc::new(db);
        let storage = Arc::new(MockStorage::new());
        let svc = DeleteService::new(
            storage.clone() as Arc<dyn StorageTrait>,
            db.clone() as Arc<dyn DeleteDb>,
        );
        (svc, storage, db)
    }

    async fn make_service_with_graph_vector() -> (
        DeleteService,
        Arc<MockStorage>,
        Arc<cognee_database::DatabaseConnection>,
        Arc<MockGraphDB>,
        Arc<MockVectorDB>,
    ) {
        let db = connect("sqlite::memory:").await.unwrap();
        initialize(&db).await.unwrap();
        let db = Arc::new(db);
        let storage = Arc::new(MockStorage::new());
        let graph_db = Arc::new(MockGraphDB::new());
        let vector_db = Arc::new(MockVectorDB::new());
        let svc = DeleteService::new(
            storage.clone() as Arc<dyn StorageTrait>,
            db.clone() as Arc<dyn DeleteDb>,
        )
        .with_graph_db(graph_db.clone() as Arc<dyn GraphDBTrait>)
        .with_vector_db(vector_db.clone() as Arc<dyn VectorDB>);
        (svc, storage, db, graph_db, vector_db)
    }

    /// Seed one dataset + one data item, attach them, and return their IDs.
    async fn seed_dataset_with_data(
        db: &cognee_database::DatabaseConnection,
        storage: &MockStorage,
        owner_id: Uuid,
        dataset_name: &str,
    ) -> (Uuid, Uuid) {
        let dataset = Dataset::new(dataset_name.to_string(), owner_id, None, Uuid::new_v4());
        let dataset_id = dataset.id;
        ops::datasets::create_dataset(db, dataset).await.unwrap();

        let location = storage.store(b"test content", "test.txt").await.unwrap();

        let data_id = Uuid::new_v4();
        let data = Data::builder(
            data_id,
            "test.txt",
            location,
            "file://test.txt",
            "txt",
            "text/plain",
            "hash_placeholder",
            owner_id,
        )
        .build();
        ops::data::create_data(db, data).await.unwrap();
        ops::datasets::attach_data_to_dataset(db, dataset_id, data_id)
            .await
            .unwrap();

        (dataset_id, data_id)
    }

    /// Seed provenance nodes in the relational DB.
    async fn seed_provenance_nodes(
        db: &cognee_database::DatabaseConnection,
        dataset_id: Uuid,
        data_id: Uuid,
        owner_id: Uuid,
        slugs: &[Uuid],
        node_type: &str,
        indexed_fields: serde_json::Value,
    ) {
        let nodes: Vec<GraphNode> = slugs
            .iter()
            .map(|slug| GraphNode {
                id: Uuid::new_v4(),
                slug: *slug,
                user_id: owner_id,
                data_id,
                dataset_id,
                pipeline_run_id: None,
                label: Some(format!("node-{slug}")),
                node_type: node_type.to_string(),
                indexed_fields: indexed_fields.clone(),
                attributes: None,
                created_at: chrono::Utc::now(),
            })
            .collect();
        ops::graph_storage::upsert_nodes(db, &nodes).await.unwrap();
    }

    /// Seed provenance edges in the relational DB.
    async fn seed_provenance_edges(
        db: &cognee_database::DatabaseConnection,
        dataset_id: Uuid,
        data_id: Uuid,
        owner_id: Uuid,
        slugs: &[Uuid],
        relationship_name: &str,
    ) {
        let edges: Vec<GraphEdge> = slugs
            .iter()
            .map(|slug| {
                per_document_row(GraphEdge {
                    id: Uuid::new_v4(),
                    slug: *slug,
                    user_id: owner_id,
                    data_id,
                    dataset_id,
                    pipeline_run_id: None,
                    source_node_id: Uuid::new_v4(),
                    destination_node_id: Uuid::new_v4(),
                    relationship_name: relationship_name.to_string(),
                    label: None,
                    attributes: None,
                    created_at: chrono::Utc::now(),
                })
            })
            .collect();
        ops::graph_storage::upsert_edges(db, &edges).await.unwrap();
    }

    // ------------------------------------------------------------------
    // Original tests (backward compatibility)
    // ------------------------------------------------------------------

    #[tokio::test]
    async fn delete_dataset_with_force_removes_dataset_and_data() {
        let (svc, storage, db) = make_service().await;
        let owner = Uuid::new_v4();
        seed_dataset_with_data(&db, &storage, owner, "test_dataset").await;

        let result = svc
            .execute(&DeleteRequest {
                scope: DeleteScope::Dataset {
                    owner_id: owner,
                    dataset_name: "test_dataset".to_string(),
                    tenant_id: None,
                },
                mode: DeleteMode::Soft,
                memory_only: false,
            })
            .await
            .expect("execute should succeed");

        assert_eq!(result.deleted_datasets, 1);
        assert_eq!(result.deleted_data, 1);

        let still_exists = cognee_database::IngestDb::get_dataset_by_name_in_tenant(
            &*db,
            "test_dataset",
            owner,
            None,
        )
        .await
        .unwrap();
        assert!(still_exists.is_none(), "dataset should be gone");
    }

    #[tokio::test]
    async fn preview_does_not_mutate_database_state() {
        let (svc, storage, db) = make_service().await;
        let owner = Uuid::new_v4();
        let (_ds_id, data_id) = seed_dataset_with_data(&db, &storage, owner, "test_dataset").await;

        let request = DeleteRequest {
            scope: DeleteScope::Dataset {
                owner_id: owner,
                dataset_name: "test_dataset".to_string(),
                tenant_id: None,
            },
            mode: DeleteMode::Soft,
            memory_only: false,
        };

        let preview = svc.preview(&request).await.expect("preview should succeed");

        assert_eq!(preview.datasets_to_delete, 1);
        assert_eq!(preview.data_to_delete, 1);

        let still_exists = cognee_database::IngestDb::get_dataset_by_name_in_tenant(
            &*db,
            "test_dataset",
            owner,
            None,
        )
        .await
        .unwrap();
        assert!(
            still_exists.is_some(),
            "dataset should still exist after preview"
        );
        let data_still_there = ops::data::get_data(&db, data_id).await.unwrap();
        assert!(
            data_still_there.is_some(),
            "data should be unchanged after preview"
        );
    }

    #[tokio::test]
    async fn delete_nonexistent_dataset_returns_validation_error() {
        let (svc, _storage, _db) = make_service().await;

        let err = svc
            .execute(&DeleteRequest {
                scope: DeleteScope::Dataset {
                    owner_id: Uuid::new_v4(),
                    dataset_name: "nonexistent".to_string(),
                    tenant_id: None,
                },
                mode: DeleteMode::Soft,
                memory_only: false,
            })
            .await
            .expect_err("should fail for nonexistent dataset");

        assert!(
            matches!(err, DeleteError::Validation(_)),
            "expected Validation error, got: {err:?}"
        );
    }

    /// Two datasets, each with its own dataset-scoped row of the same
    /// content, both pointing at one content-addressed stored file (as the
    /// rows of a Python-compatible file store do). Returns the rows' ids and
    /// the shared location.
    async fn seed_same_content_in_two_datasets(
        db: &cognee_database::DatabaseConnection,
        storage: &MockStorage,
        owner: Uuid,
        names: [&str; 2],
    ) -> ([Uuid; 2], [Uuid; 2], String) {
        let location = storage
            .store(b"shared content", "shared.txt")
            .await
            .unwrap();
        let mut dataset_ids = [Uuid::nil(); 2];
        let mut data_ids = [Uuid::nil(); 2];
        for (i, name) in names.into_iter().enumerate() {
            let ds = Dataset::new(name.to_string(), owner, None, Uuid::new_v4());
            dataset_ids[i] = ds.id;
            ops::datasets::create_dataset(db, ds).await.unwrap();
            data_ids[i] = Uuid::new_v4();
            let data = Data::builder(
                data_ids[i],
                "shared.txt",
                location.clone(),
                "file://shared.txt",
                "txt",
                "text/plain",
                "shared_hash",
                owner,
            )
            .dataset_id(dataset_ids[i])
            .build();
            ops::data::create_data(db, data).await.unwrap();
        }
        (dataset_ids, data_ids, location)
    }

    /// Rows are dataset-scoped: deleting a dataset deletes its own row and
    /// leaves the other dataset's row of the same content alone, and the
    /// content-addressed file they share stays while that row references it.
    #[tokio::test]
    async fn shared_data_not_deleted_while_linked_to_another_dataset() {
        let (svc, storage, db) = make_service().await;
        let owner = Uuid::new_v4();
        let (_, [row1, row2], location) =
            seed_same_content_in_two_datasets(&db, &storage, owner, ["dataset1", "dataset2"]).await;

        let result = svc
            .execute(&DeleteRequest {
                scope: DeleteScope::Dataset {
                    owner_id: owner,
                    dataset_name: "dataset1".to_string(),
                    tenant_id: None,
                },
                mode: DeleteMode::Soft,
                memory_only: false,
            })
            .await
            .expect("execute should succeed");

        assert_eq!(result.deleted_datasets, 1);
        assert_eq!(result.deleted_data, 1, "dataset1's own row is deleted");
        assert!(ops::data::get_data(&db, row1).await.unwrap().is_none());
        assert!(
            ops::data::get_data(&db, row2).await.unwrap().is_some(),
            "dataset2's row must survive"
        );
        assert!(
            storage.exists(&location).await.unwrap(),
            "the shared file stays while dataset2's row references it"
        );
    }

    /// The shared file goes with the last row that references it (Python
    /// `remove_data_file_if_unreferenced`).
    #[tokio::test]
    async fn data_deleted_when_last_dataset_link_removed() {
        let (svc, storage, db) = make_service().await;
        let owner = Uuid::new_v4();
        let (_, [_, row2], location) =
            seed_same_content_in_two_datasets(&db, &storage, owner, ["dataset1", "dataset2"]).await;

        for name in ["dataset1", "dataset2"] {
            svc.execute(&DeleteRequest {
                scope: DeleteScope::Dataset {
                    owner_id: owner,
                    dataset_name: name.to_string(),
                    tenant_id: None,
                },
                mode: DeleteMode::Soft,
                memory_only: false,
            })
            .await
            .expect("delete dataset");
        }

        assert!(ops::data::get_data(&db, row2).await.unwrap().is_none());
        assert!(
            !storage.exists(&location).await.unwrap(),
            "the file is removed with its last reference"
        );
    }

    /// Seed one row per dataset whose raw location is the derived text and
    /// whose original is the uploaded image/audio, as `add` stores them.
    /// `shared_original` makes both rows point at one original.
    async fn seed_derived_rows(
        db: &cognee_database::DatabaseConnection,
        storage: &MockStorage,
        owner: Uuid,
        names: &[&str],
        shared_original: bool,
    ) -> (Vec<Uuid>, Vec<String>, Vec<String>) {
        let mut ids = vec![];
        let mut raws = vec![];
        let mut originals = vec![];
        let shared = storage.store(b"image bytes", "image.png").await.unwrap();
        for (i, name) in names.iter().enumerate() {
            let ds = Dataset::new(name.to_string(), owner, None, Uuid::new_v4());
            let ds_id = ds.id;
            ops::datasets::create_dataset(db, ds).await.unwrap();
            let raw = storage
                .store(format!("description {i}").as_bytes(), "text_x.txt")
                .await
                .unwrap();
            let original = if shared_original {
                shared.clone()
            } else {
                storage.store(b"image bytes", "image.png").await.unwrap()
            };
            let id = Uuid::new_v4();
            let data = Data::builder(
                id,
                "image.png",
                raw.clone(),
                original.clone(),
                "txt",
                "text/plain",
                format!("hash{i}"),
                owner,
            )
            .dataset_id(ds_id)
            .build();
            ops::data::create_data(db, data).await.unwrap();
            ids.push(id);
            raws.push(raw);
            originals.push(original);
        }
        (ids, raws, originals)
    }

    async fn delete_dataset_named(svc: &DeleteService, owner: Uuid, name: &str) -> DeleteResult {
        svc.execute(&DeleteRequest {
            scope: DeleteScope::Dataset {
                owner_id: owner,
                dataset_name: name.to_string(),
                tenant_id: None,
            },
            mode: DeleteMode::Soft,
            memory_only: false,
        })
        .await
        .expect("delete dataset")
    }

    /// An image/audio add stores the derived text as `raw_data_location` and
    /// the upload as `original_data_location`; delete removes both files
    /// (Python `delete_data_entity`, `SqlAlchemyAdapter.py:437-450`).
    #[tokio::test]
    async fn delete_removes_derived_text_and_original_upload() {
        let (svc, storage, db) = make_service().await;
        let owner = Uuid::new_v4();
        let (_, raws, originals) = seed_derived_rows(&db, &storage, owner, &["ds"], false).await;

        let result = delete_dataset_named(&svc, owner, "ds").await;

        assert_eq!(result.deleted_storage_files, 2);
        assert!(!storage.exists(&raws[0]).await.unwrap());
        assert!(!storage.exists(&originals[0]).await.unwrap());
    }

    /// A second row sharing the original keeps it until its own delete.
    #[tokio::test]
    async fn delete_keeps_original_another_row_references() {
        let (svc, storage, db) = make_service().await;
        let owner = Uuid::new_v4();
        let (_, raws, originals) =
            seed_derived_rows(&db, &storage, owner, &["ds1", "ds2"], true).await;

        delete_dataset_named(&svc, owner, "ds1").await;
        assert!(!storage.exists(&raws[0]).await.unwrap());
        assert!(
            storage.exists(&originals[0]).await.unwrap(),
            "the original stays while ds2's row references it"
        );
        assert!(storage.exists(&raws[1]).await.unwrap());

        delete_dataset_named(&svc, owner, "ds2").await;
        assert!(!storage.exists(&originals[0]).await.unwrap());
    }

    /// An original outside the storage root (the user's own file, a URL) is
    /// never removed.
    #[tokio::test]
    async fn delete_never_touches_original_outside_storage() {
        let (svc, storage, db) = make_service().await;
        let owner = Uuid::new_v4();
        let ds = Dataset::new("ds".to_string(), owner, None, Uuid::new_v4());
        let ds_id = ds.id;
        ops::datasets::create_dataset(&db, ds).await.unwrap();
        let raw = storage.store(b"text", "t.txt").await.unwrap();
        let data = Data::builder(
            Uuid::new_v4(),
            "a",
            raw.clone(),
            "https://example.com/a.png",
            "txt",
            "text/plain",
            "h",
            owner,
        )
        .dataset_id(ds_id)
        .build();
        ops::data::create_data(&db, data).await.unwrap();

        let result = delete_dataset_named(&svc, owner, "ds").await;

        assert_eq!(result.deleted_storage_files, 1);
        assert!(result.warnings.is_empty(), "{:?}", result.warnings);
        assert!(!storage.exists(&raw).await.unwrap());
    }

    /// On a filesystem backend the stored locations are absolute `file://`
    /// URIs: an original under the storage root is removed with the derived
    /// text, one outside it (the user's own file) is kept.
    #[tokio::test]
    async fn delete_on_local_storage_removes_managed_original_only() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let db = connect("sqlite::memory:").await.unwrap();
        initialize(&db).await.unwrap();
        let db = Arc::new(db);
        let storage = Arc::new(cognee_storage::LocalStorage::new(root.path().to_path_buf()));
        let svc = DeleteService::new(
            storage.clone() as Arc<dyn StorageTrait>,
            db.clone() as Arc<dyn DeleteDb>,
        );
        let owner = Uuid::new_v4();
        let uri = |key: &str| format!("file://{}", root.path().join(key).display());
        let user_file = outside.path().join("photo.png");
        std::fs::write(&user_file, b"user bytes").unwrap();

        let mut files = vec![];
        for (i, name) in ["managed", "user"].iter().enumerate() {
            let ds = Dataset::new(name.to_string(), owner, None, Uuid::new_v4());
            let ds_id = ds.id;
            ops::datasets::create_dataset(&db, ds).await.unwrap();
            let raw_name = format!("text_x{i}.txt");
            let raw = uri(&storage.store(b"description", &raw_name).await.unwrap());
            let original = if i == 0 {
                uri(&storage.store(b"image bytes", "image.png").await.unwrap())
            } else {
                format!("file://{}", user_file.display())
            };
            let data = Data::builder(
                Uuid::new_v4(),
                "image.png",
                raw.clone(),
                original.clone(),
                "txt",
                "text/plain",
                format!("hash{i}"),
                owner,
            )
            .dataset_id(ds_id)
            .build();
            ops::data::create_data(&db, data).await.unwrap();
            files.push((raw, original));
        }

        let result = delete_dataset_named(&svc, owner, "managed").await;
        assert_eq!(result.deleted_storage_files, 2);
        assert!(!storage.exists(&files[0].0).await.unwrap());
        assert!(!storage.exists(&files[0].1).await.unwrap());

        let result = delete_dataset_named(&svc, owner, "user").await;
        assert_eq!(result.deleted_storage_files, 1);
        assert!(result.warnings.is_empty(), "{:?}", result.warnings);
        assert!(!storage.exists(&files[1].0).await.unwrap());
        assert!(user_file.exists(), "the user's own file is never removed");
    }

    /// A file an in-flight add has claimed (its row is not saved yet) is
    /// kept by a delete of the last row that points at it now (Python
    /// `stored_file_claims`).
    #[tokio::test]
    async fn delete_keeps_a_file_an_add_has_claimed() {
        let root = tempfile::tempdir().unwrap();
        let db = Arc::new(connect("sqlite::memory:").await.unwrap());
        initialize(&db).await.unwrap();
        let storage = Arc::new(cognee_storage::LocalStorage::new(root.path().to_path_buf()));
        let svc = DeleteService::new(
            storage.clone() as Arc<dyn StorageTrait>,
            db.clone() as Arc<dyn DeleteDb>,
        );
        let owner = Uuid::new_v4();
        let location = storage
            .store(b"shared text", "text_shared.txt")
            .await
            .unwrap();
        let raw = format!("file://{}", root.path().join(&location).display());
        let ds = Dataset::new("ds".to_string(), owner, None, Uuid::new_v4());
        let ds_id = ds.id;
        ops::datasets::create_dataset(&db, ds).await.unwrap();
        let data = Data::builder(
            Uuid::new_v4(),
            "doc",
            raw.clone(),
            raw.clone(),
            "txt",
            "text/plain",
            "hash",
            owner,
        )
        .dataset_id(ds_id)
        .build();
        ops::data::create_data(&db, data).await.unwrap();

        let in_flight_add = cognee_storage::ClaimScope::default();
        in_flight_add.claim(&storage.get_full_path(&location)).await;
        let result = delete_dataset_named(&svc, owner, "ds").await;

        assert_eq!(result.deleted_data, 1);
        assert_eq!(result.deleted_storage_files, 0);
        assert!(
            storage.exists(&raw).await.unwrap(),
            "the claimed file is kept"
        );
    }

    #[tokio::test]
    async fn delete_dataset_with_wrong_owner_returns_validation_error() {
        let (svc, storage, db) = make_service().await;
        let owner_a = Uuid::new_v4();
        let owner_b = Uuid::new_v4();

        seed_dataset_with_data(&db, &storage, owner_a, "owner_a_dataset").await;

        let err = svc
            .execute(&DeleteRequest {
                scope: DeleteScope::Dataset {
                    owner_id: owner_b,
                    dataset_name: "owner_a_dataset".to_string(),
                    tenant_id: None,
                },
                mode: DeleteMode::Soft,
                memory_only: false,
            })
            .await
            .expect_err("should fail for wrong owner");

        assert!(
            matches!(err, DeleteError::Validation(_)),
            "expected Validation error for wrong owner, got: {err:?}"
        );
    }

    // ------------------------------------------------------------------
    // New tests: graph/vector cleanup
    // ------------------------------------------------------------------

    #[tokio::test]
    async fn delete_dataset_cleans_graph_nodes() {
        let (svc, storage, db, graph_db, _vector_db) = make_service_with_graph_vector().await;
        let owner = Uuid::new_v4();
        let (dataset_id, data_id) = seed_dataset_with_data(&db, &storage, owner, "graph_ds").await;

        // Seed provenance and graph nodes
        let slug1 = Uuid::new_v4();
        let slug2 = Uuid::new_v4();
        seed_provenance_nodes(
            &db,
            dataset_id,
            data_id,
            owner,
            &[slug1, slug2],
            "Entity",
            serde_json::json!(["name"]),
        )
        .await;

        // Add matching nodes to graph DB
        graph_db
            .add_node_raw(serde_json::json!({"id": slug1.to_string(), "name": "Alice"}))
            .await
            .unwrap();
        graph_db
            .add_node_raw(serde_json::json!({"id": slug2.to_string(), "name": "Bob"}))
            .await
            .unwrap();
        assert_eq!(graph_db.node_count(), 2);

        // Execute delete
        let result = svc
            .execute(&DeleteRequest {
                scope: DeleteScope::Dataset {
                    owner_id: owner,
                    dataset_name: "graph_ds".to_string(),
                    tenant_id: None,
                },
                mode: DeleteMode::Soft,
                memory_only: false,
            })
            .await
            .expect("execute should succeed");

        assert_eq!(result.deleted_datasets, 1);
        assert_eq!(result.deleted_graph_nodes, 2);
        assert_eq!(graph_db.node_count(), 0, "graph nodes should be cleaned up");
    }

    /// A dataset delete in one shared store removes an edge whose last
    /// per-document row the dataset held, although another dataset keeps both
    /// its endpoints (SDK-1694 O6, as Python's graph-provenance delete removes
    /// every edge whose last source ref goes). An edge only a Python-shaped
    /// row names (keyed without its `data_id`, the first writer's) stays: that
    /// row cannot say no other document holds it.
    #[tokio::test]
    async fn delete_dataset_removes_the_edges_only_it_held() {
        let (svc, storage, db, graph_db, _vector_db) = make_service_with_graph_vector().await;
        let owner = Uuid::new_v4();
        let (dataset_id, data_id) = seed_dataset_with_data(&db, &storage, owner, "edges_ds").await;
        let (other_dataset, other_data) =
            seed_dataset_with_data(&db, &storage, owner, "keeps_ds").await;
        let (apple, fruit, pear) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        for (dataset, data) in [(dataset_id, data_id), (other_dataset, other_data)] {
            seed_provenance_nodes(
                &db,
                dataset,
                data,
                owner,
                &[apple, fruit, pear],
                "Entity",
                serde_json::json!([]),
            )
            .await;
        }
        for id in [apple, fruit, pear] {
            graph_db
                .add_node_raw(serde_json::json!({"id": id.to_string(), "name": "n"}))
                .await
                .unwrap();
        }
        // Per-document rows, as cognify writes them.
        let row = |source: Uuid, relationship: &str, label: Option<&str>, id: Uuid| GraphEdge {
            id,
            slug: Uuid::new_v4(),
            user_id: owner,
            data_id,
            dataset_id,
            pipeline_run_id: None,
            source_node_id: source,
            destination_node_id: fruit,
            relationship_name: relationship.to_string(),
            label: label.map(str::to_string),
            attributes: None,
            created_at: chrono::Utc::now(),
        };
        let per_document = |source: Uuid, relationship: &str| {
            cognee_database::provenance_ids::provenance_edge_id(
                None,
                owner,
                dataset_id,
                data_id,
                source,
                relationship,
                fruit,
            )
        };
        let is_a = row(apple, "is_a", None, per_document(apple, "is_a"));
        let likes = row(apple, "likes", Some("likes"), per_document(apple, "likes"));
        // A Python-shaped row: no `data_id` in its id.
        let python = row(
            pear,
            "is_a",
            Some("is_a"),
            cognee_database::provenance_ids::per_edge_provenance_edge_id(
                None, owner, dataset_id, pear, "is_a", fruit,
            ),
        );
        ops::graph_storage::upsert_edges(&db, &[is_a, likes, python])
            .await
            .unwrap();
        for (source, relationship) in [(apple, "is_a"), (apple, "likes"), (pear, "is_a")] {
            graph_db
                .add_edge(&source.to_string(), &fruit.to_string(), relationship, None)
                .await
                .unwrap();
        }

        let result = svc
            .execute(&DeleteRequest {
                scope: DeleteScope::Dataset {
                    owner_id: owner,
                    dataset_name: "edges_ds".to_string(),
                    tenant_id: None,
                },
                mode: DeleteMode::Soft,
                memory_only: false,
            })
            .await
            .expect("execute should succeed");

        assert!(
            result.warnings.is_empty(),
            "a Python-shaped row is expected to stay: {:?}",
            result.warnings
        );
        assert_eq!(
            graph_db.node_count(),
            3,
            "the other dataset keeps the nodes"
        );
        let (_, edges) = graph_db.get_graph_data().await.unwrap();
        let left: BTreeSet<(String, String)> = edges
            .into_iter()
            .map(|(source, _, relationship, _)| (source, relationship))
            .collect();
        assert_eq!(
            left,
            BTreeSet::from([(pear.to_string(), "is_a".to_string())]),
            "the dataset's own edges go; the one a Python-shaped row names stays"
        );
    }

    /// A ledger row of `source -relationship-> target` for `data` in `dataset`,
    /// keyed per document under `tenant`.
    fn tenant_row(
        tenant: Option<Uuid>,
        owner: Uuid,
        dataset: Uuid,
        data: Uuid,
        (source, relationship, target): (Uuid, &str, Uuid),
    ) -> GraphEdge {
        GraphEdge {
            id: cognee_database::provenance_ids::provenance_edge_id(
                tenant,
                owner,
                dataset,
                data,
                source,
                relationship,
                target,
            ),
            slug: Uuid::new_v4(),
            user_id: owner,
            data_id: data,
            dataset_id: dataset,
            pipeline_run_id: None,
            source_node_id: source,
            destination_node_id: target,
            relationship_name: relationship.to_string(),
            label: Some(relationship.to_string()),
            attributes: None,
            created_at: chrono::Utc::now(),
        }
    }

    fn graph_node_row(slug: Uuid) -> GraphNode {
        GraphNode {
            id: Uuid::new_v4(),
            slug,
            user_id: Uuid::nil(),
            data_id: Uuid::nil(),
            dataset_id: Uuid::nil(),
            pipeline_run_id: None,
            label: None,
            node_type: "Entity".to_string(),
            indexed_fields: serde_json::json!([]),
            attributes: None,
            created_at: chrono::Utc::now(),
        }
    }

    /// SDK-1565 S4: a row written under a tenant the delete does not try
    /// matches neither key, so its edge stays — reported once per graph edge,
    /// not per row. Rows it can place say nothing: per-document rows (whose
    /// edge goes), Python-shaped rows, nil rows, ontology rows, and a foreign
    /// row whose edge goes anyway (an endpoint is deleted, or another row of
    /// the edge is per-document).
    #[test]
    fn a_row_of_another_tenant_is_reported_once_per_edge() {
        let (owner, dataset, data) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        let (other_data, foreign) = (Uuid::new_v4(), Some(Uuid::new_v4()));
        let (alice, acme, bob) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        let tenants = [None];
        let works_at = (alice, "works_at", acme);

        let row = |tenant, data, edge| tenant_row(tenant, owner, dataset, data, edge);
        let mut python = row(None, data, (alice, "likes", acme));
        python.id = cognee_database::provenance_ids::per_edge_provenance_edge_id(
            None, owner, dataset, alice, "likes", acme,
        );
        let mut nil = row(None, Uuid::nil(), (acme, "owns", alice));
        nil.id = Uuid::new_v4();
        let mut ontology = row(foreign, data, (acme, "is_a", alice));
        ontology.attributes = Some(serde_json::json!({ "ontology_valid": "true" }));
        let quiet = [
            row(None, data, works_at),
            python,
            nil,
            ontology,
            // Its edge goes with `bob`.
            row(foreign, data, (bob, "knows", alice)),
        ];
        let bob_node = [graph_node_row(bob)];
        assert_eq!(
            foreign_tenant_edges_warning(&quiet, &bob_node, &tenants),
            None
        );
        // Another document's per-document row takes the edge anyway.
        let taken = [
            row(foreign, data, works_at),
            row(None, other_data, works_at),
        ];
        assert_eq!(foreign_tenant_edges_warning(&taken, &[], &tenants), None);

        let kept = [
            row(foreign, data, works_at),
            row(foreign, other_data, works_at),
            row(foreign, data, (alice, "founded", acme)),
        ];
        let warning = foreign_tenant_edges_warning(&kept, &[], &tenants)
            .expect("the foreign rows' edges stay");
        assert!(warning.starts_with("2 graph edge(s)"), "{warning}");
        // Under the right tenant they are per-document and go.
        assert_eq!(
            foreign_tenant_edges_warning(&kept, &[], &[None, foreign]),
            None
        );
        assert_eq!(removed_edges(&kept, &[], &[None, foreign]).len(), 3);
    }

    /// SDK-1565 S4: an ontology edge's row is never per-document, although
    /// its id is the per-document key: a store from before SDK-1694 O5a holds
    /// one such row for an edge later documents also produced without a row.
    #[test]
    fn an_ontology_edge_row_is_not_per_document() {
        let (owner, dataset, data) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        let edge = (Uuid::new_v4(), "subclass_of", Uuid::new_v4());
        for (valid, per_document) in [
            (serde_json::json!("true"), false),
            (serde_json::json!(true), false),
            (serde_json::json!("True"), false),
            (serde_json::json!("false"), true),
        ] {
            let mut row = tenant_row(None, owner, dataset, data, edge);
            row.attributes = Some(serde_json::json!({ "ontology_valid": valid }));
            assert_eq!(written_per_document(&row, &[None]), per_document, "{valid}");
        }
    }

    /// SDK-1565 S4, the ontology hazard end to end on hand-built rows shaped
    /// as a store from before SDK-1694 O5a holds them: dataset A's document
    /// wrote an ontology edge's only row (the both-endpoints-agree heuristic
    /// gave it a real `data_id`, keyed per document); dataset B's document
    /// produced the same edge through its own ontology lookup but, the edge
    /// being in the graph already, got no row. Deleting A keeps the edge B
    /// still produces, and keeps quiet about it.
    #[tokio::test]
    async fn a_dataset_delete_keeps_an_ontology_edge_another_lookup_produced() {
        let (svc, storage, db, graph_db, _vector_db) = make_service_with_graph_vector().await;
        let owner = Uuid::new_v4();
        let (dataset_id, data_id) = seed_dataset_with_data(&db, &storage, owner, "a_ds").await;
        let (other_dataset, other_data) =
            seed_dataset_with_data(&db, &storage, owner, "b_ds").await;
        let (fruit, food) = (Uuid::new_v4(), Uuid::new_v4());
        for (dataset, data) in [(dataset_id, data_id), (other_dataset, other_data)] {
            seed_provenance_nodes(
                &db,
                dataset,
                data,
                owner,
                &[fruit, food],
                "EntityType",
                serde_json::json!([]),
            )
            .await;
        }
        for id in [fruit, food] {
            graph_db
                .add_node_raw(serde_json::json!({"id": id.to_string(), "name": "n"}))
                .await
                .unwrap();
        }
        let mut row = tenant_row(None, owner, dataset_id, data_id, (fruit, "is_a", food));
        row.attributes = Some(serde_json::json!({
            "ontology_valid": "true",
            "relationship_name": "is_a",
        }));
        ops::graph_storage::upsert_edges(&db, &[row]).await.unwrap();
        graph_db
            .add_edge(&fruit.to_string(), &food.to_string(), "is_a", None)
            .await
            .unwrap();

        let request = DeleteRequest {
            scope: DeleteScope::Dataset {
                owner_id: owner,
                dataset_name: "a_ds".to_string(),
                tenant_id: None,
            },
            mode: DeleteMode::Soft,
            memory_only: false,
        };
        let preview = svc.preview(&request).await.expect("preview");
        let result = svc.execute(&request).await.expect("execute");

        let (_, edges) = graph_db.get_graph_data().await.unwrap();
        assert_eq!(edges.len(), 1, "B's ontology edge stays: {edges:?}");
        assert_eq!(result.deleted_graph_edges, 0);
        assert_eq!(preview.graph_edges_to_delete, 0);
        assert!(result.warnings.is_empty(), "{:?}", result.warnings);
    }

    /// SDK-1565 S4: a row a document of a tenant-less dataset wrote under a
    /// tenant (the writer's, which the row does not record) matches no
    /// candidate key; its edge stays, and both the dataset and the data
    /// delete say so instead of leaving it silently.
    #[tokio::test]
    async fn a_delete_reports_the_edges_of_rows_from_another_tenant() {
        for data_scope in [false, true] {
            let (svc, storage, db, graph_db, _vector_db) = make_service_with_graph_vector().await;
            let owner = Uuid::new_v4();
            let (dataset_id, data_id) =
                seed_dataset_with_data(&db, &storage, owner, "edges_ds").await;
            let (other_dataset, other_data) =
                seed_dataset_with_data(&db, &storage, owner, "keeps_ds").await;
            let (alice, acme) = (Uuid::new_v4(), Uuid::new_v4());
            for (dataset, data) in [(dataset_id, data_id), (other_dataset, other_data)] {
                seed_provenance_nodes(
                    &db,
                    dataset,
                    data,
                    owner,
                    &[alice, acme],
                    "Entity",
                    serde_json::json!([]),
                )
                .await;
            }
            for id in [alice, acme] {
                graph_db
                    .add_node_raw(serde_json::json!({"id": id.to_string(), "name": "n"}))
                    .await
                    .unwrap();
            }
            let writer_tenant = Some(Uuid::new_v4());
            let rows = [
                tenant_row(
                    writer_tenant,
                    owner,
                    dataset_id,
                    data_id,
                    (alice, "works_at", acme),
                ),
                tenant_row(None, owner, dataset_id, data_id, (alice, "likes", acme)),
            ];
            ops::graph_storage::upsert_edges(&db, &rows).await.unwrap();
            for relationship in ["works_at", "likes"] {
                graph_db
                    .add_edge(&alice.to_string(), &acme.to_string(), relationship, None)
                    .await
                    .unwrap();
            }

            let scope = if data_scope {
                DeleteScope::DataInDataset {
                    dataset_id,
                    data_id,
                    delete_dataset_if_empty: false,
                }
            } else {
                DeleteScope::Dataset {
                    owner_id: owner,
                    dataset_name: "edges_ds".to_string(),
                    tenant_id: None,
                }
            };
            let result = svc
                .execute(&DeleteRequest {
                    scope,
                    mode: DeleteMode::Soft,
                    memory_only: false,
                })
                .await
                .expect("execute should succeed");

            let (_, edges) = graph_db.get_graph_data().await.unwrap();
            let left: Vec<String> = edges.into_iter().map(|(_, _, rel, _)| rel).collect();
            assert_eq!(left, ["works_at"], "data scope {data_scope}");
            assert_eq!(result.deleted_graph_edges, 1, "data scope {data_scope}");
            let reported: Vec<&String> = result
                .warnings
                .iter()
                .filter(|w| w.contains("under a tenant other than the dataset's"))
                .collect();
            assert_eq!(
                reported.len(),
                1,
                "data scope {data_scope}: {:?}",
                result.warnings
            );
            assert!(
                reported[0].starts_with("1 graph edge(s)"),
                "{}",
                reported[0]
            );
        }
    }

    /// The graph of the edge-count tests (SDK-1565), seeded into a shared
    /// store. The deleted dataset's item `a1` names `alice`, `acme` and `bob`,
    /// the dataset `keeps_ds` names `alice` and `acme`, so only `bob` leaves
    /// the graph. `a1`'s per-document rows:
    ///
    /// - `bob -knows-> alice`: cascades with `bob`;
    /// - `alice -works_at-> acme`: both endpoints stay, removed directly;
    /// - `alice -employs-> acme`, which `keeps_ds` also holds: stays.
    ///
    /// With `second_item`, a second item `a2` of the dataset also produced
    /// `alice -works_at-> acme` (a second row for the same graph edge).
    ///
    /// Returns the deleted dataset's id, `a1`, `a2` (if any) and the
    /// `(source, relationship, target)` edges seeded into the graph.
    async fn seed_edge_count_graph(
        db: &cognee_database::DatabaseConnection,
        storage: &MockStorage,
        graph_db: &MockGraphDB,
        owner: Uuid,
        second_item: bool,
    ) -> (Uuid, Uuid, Option<Uuid>, [(Uuid, &'static str, Uuid); 3]) {
        let (dataset_id, a1) = seed_dataset_with_data(db, storage, owner, "edges_ds").await;
        let (keeps, k1) = seed_dataset_with_data(db, storage, owner, "keeps_ds").await;
        let a2 = if second_item {
            let a2 = Uuid::new_v4();
            let location = storage.store(b"other content", "a2.txt").await.unwrap();
            let data = Data::builder(
                a2,
                "a2.txt",
                location,
                "file://a2.txt",
                "txt",
                "text/plain",
                "hash_a2",
                owner,
            )
            .build();
            ops::data::create_data(db, data).await.unwrap();
            ops::datasets::attach_data_to_dataset(db, dataset_id, a2)
                .await
                .unwrap();
            Some(a2)
        } else {
            None
        };
        let (alice, acme, bob) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        seed_provenance_nodes(
            db,
            dataset_id,
            a1,
            owner,
            &[alice, acme, bob],
            "Entity",
            serde_json::json!([]),
        )
        .await;
        seed_provenance_nodes(
            db,
            keeps,
            k1,
            owner,
            &[alice, acme],
            "Entity",
            serde_json::json!([]),
        )
        .await;
        let row = |dataset: Uuid, data: Uuid, source: Uuid, relationship: &str, target: Uuid| {
            per_document_row(GraphEdge {
                id: Uuid::new_v4(),
                slug: Uuid::new_v4(),
                user_id: owner,
                data_id: data,
                dataset_id: dataset,
                pipeline_run_id: None,
                source_node_id: source,
                destination_node_id: target,
                relationship_name: relationship.to_string(),
                label: None,
                attributes: None,
                created_at: chrono::Utc::now(),
            })
        };
        let mut rows = vec![
            row(dataset_id, a1, bob, "knows", alice),
            row(dataset_id, a1, alice, "works_at", acme),
            row(dataset_id, a1, alice, "employs", acme),
            row(keeps, k1, alice, "employs", acme),
        ];
        if let Some(a2) = a2 {
            rows.push(row(dataset_id, a2, alice, "works_at", acme));
        }
        ops::graph_storage::upsert_edges(db, &rows).await.unwrap();
        for id in [alice, acme, bob] {
            graph_db
                .add_node_raw(serde_json::json!({"id": id.to_string(), "name": "n"}))
                .await
                .unwrap();
        }
        let edges = [
            (bob, "knows", alice),
            (alice, "works_at", acme),
            (alice, "employs", acme),
        ];
        for (source, relationship, target) in edges {
            graph_db
                .add_edge(&source.to_string(), &target.to_string(), relationship, None)
                .await
                .unwrap();
        }
        (dataset_id, a1, a2, edges)
    }

    /// Whether the graph still holds `(source, relationship, target)`.
    async fn graph_holds(graph_db: &MockGraphDB, edge: (Uuid, &str, Uuid)) -> bool {
        let (source, relationship, target) = edge;
        graph_db
            .has_edge(&source.to_string(), &target.to_string(), relationship)
            .await
            .unwrap()
    }

    /// A dataset delete reports the graph edges it removed and its preview
    /// predicts the same number (SDK-1565): the edge cascading with `bob`
    /// and the one removed directly although both endpoints stay — counted
    /// once though two items' rows name it — but not the one another dataset
    /// holds. The count is what left the graph.
    #[tokio::test]
    async fn a_dataset_delete_counts_and_previews_the_graph_edges_it_removes() {
        let (svc, storage, db, graph_db, _vector_db) = make_service_with_graph_vector().await;
        let owner = Uuid::new_v4();
        let (_, _, _, [knows, works_at, employs]) =
            seed_edge_count_graph(&db, &storage, &graph_db, owner, true).await;
        let request = DeleteRequest {
            scope: DeleteScope::Dataset {
                owner_id: owner,
                dataset_name: "edges_ds".to_string(),
                tenant_id: None,
            },
            mode: DeleteMode::Soft,
            memory_only: false,
        };

        let preview = svc.preview(&request).await.expect("preview should succeed");
        assert_eq!(preview.graph_edges_to_delete, 2);
        let before = graph_db.edge_count();
        let result = svc.execute(&request).await.expect("execute should succeed");

        assert_eq!(result.deleted_graph_edges, preview.graph_edges_to_delete);
        assert_eq!(before - graph_db.edge_count(), result.deleted_graph_edges);
        assert!(!graph_holds(&graph_db, knows).await);
        assert!(!graph_holds(&graph_db, works_at).await);
        assert!(graph_holds(&graph_db, employs).await);
    }

    /// The same for a data-item delete, in both scopes: the item's edges that
    /// leave the graph are counted, previewed and executed alike. Its
    /// dataset's other item `a2` still holds `works_at`, so only the edge
    /// cascading with `bob` goes; without `a2`, `works_at` goes too.
    #[tokio::test]
    async fn a_data_delete_counts_and_previews_the_graph_edges_it_removes() {
        for second_item in [false, true] {
            for by_id in [false, true] {
                let (svc, storage, db, graph_db, _vector_db) =
                    make_service_with_graph_vector().await;
                let owner = Uuid::new_v4();
                let (dataset_id, a1, _, [knows, works_at, employs]) =
                    seed_edge_count_graph(&db, &storage, &graph_db, owner, second_item).await;
                let scope = if by_id {
                    DeleteScope::DataInDataset {
                        dataset_id,
                        data_id: a1,
                        delete_dataset_if_empty: false,
                    }
                } else {
                    DeleteScope::Data {
                        owner_id: owner,
                        data_id: a1,
                        dataset_name: Some("edges_ds".to_string()),
                        delete_dataset_if_empty: false,
                        tenant_id: None,
                    }
                };
                let request = DeleteRequest {
                    scope,
                    mode: DeleteMode::Soft,
                    memory_only: false,
                };
                let case = format!("second_item {second_item}, by_id {by_id}");

                let preview = svc.preview(&request).await.expect("preview should succeed");
                let expected = if second_item { 1 } else { 2 };
                assert_eq!(preview.graph_edges_to_delete, expected, "{case}");
                let before = graph_db.edge_count();
                let result = svc.execute(&request).await.expect("execute should succeed");

                assert_eq!(
                    result.deleted_graph_edges, preview.graph_edges_to_delete,
                    "{case}"
                );
                assert_eq!(
                    before - graph_db.edge_count(),
                    result.deleted_graph_edges,
                    "{case}"
                );
                assert!(!graph_holds(&graph_db, knows).await, "{case}");
                assert_eq!(
                    graph_holds(&graph_db, works_at).await,
                    second_item,
                    "{case}"
                );
                assert!(graph_holds(&graph_db, employs).await, "{case}");
            }
        }
    }

    /// A data-item delete that also deletes the emptied dataset counts each
    /// edge once: the dataset's cleanup takes the item's rows, and the
    /// item's own cleanup then finds none.
    #[tokio::test]
    async fn a_data_delete_that_empties_its_dataset_counts_each_edge_once() {
        let (svc, storage, db, graph_db, _vector_db) = make_service_with_graph_vector().await;
        let owner = Uuid::new_v4();
        let (dataset_id, a1, _, _) =
            seed_edge_count_graph(&db, &storage, &graph_db, owner, false).await;
        let request = DeleteRequest {
            scope: DeleteScope::DataInDataset {
                dataset_id,
                data_id: a1,
                delete_dataset_if_empty: true,
            },
            mode: DeleteMode::Soft,
            memory_only: false,
        };

        let preview = svc.preview(&request).await.expect("preview should succeed");
        assert_eq!(preview.datasets_to_delete, 1);
        assert_eq!(preview.graph_edges_to_delete, 2);
        let before = graph_db.edge_count();
        let result = svc.execute(&request).await.expect("execute should succeed");
        assert_eq!(result.deleted_graph_edges, preview.graph_edges_to_delete);
        assert_eq!(before - graph_db.edge_count(), result.deleted_graph_edges);
    }

    /// A ledger edge row of `dataset` for `data`: per-document (as cognify
    /// writes one since SDK-1694 O5a) or, with `legacy`, keyed as a row
    /// written before then.
    fn edge_row(
        owner: Uuid,
        dataset: Uuid,
        data: Uuid,
        (source, relationship, target): (Uuid, &str, Uuid),
        legacy: bool,
    ) -> GraphEdge {
        let row = GraphEdge {
            id: Uuid::new_v4(),
            slug: Uuid::new_v4(),
            user_id: owner,
            data_id: data,
            dataset_id: dataset,
            pipeline_run_id: None,
            source_node_id: source,
            destination_node_id: target,
            relationship_name: relationship.to_string(),
            label: None,
            attributes: None,
            created_at: chrono::Utc::now(),
        };
        if legacy { row } else { per_document_row(row) }
    }

    /// Add `nodes` and `edges` to the mock graph.
    async fn seed_graph(graph_db: &MockGraphDB, nodes: &[Uuid], edges: &[(Uuid, &str, Uuid)]) {
        for id in nodes {
            graph_db
                .add_node_raw(serde_json::json!({"id": id.to_string(), "name": "n"}))
                .await
                .unwrap();
        }
        for (source, relationship, target) in edges {
            graph_db
                .add_edge(&source.to_string(), &target.to_string(), relationship, None)
                .await
                .unwrap();
        }
    }

    /// Two datasets deleted together are cleaned up one after the other, each
    /// counting the edges its own rows name. A legacy row of the first whose
    /// endpoint only the second names is not the first's to count (its
    /// endpoint stays while the first is cleaned up) nor the second's (not
    /// its row): the preview counts per dataset too, rather than over the
    /// set.
    #[tokio::test]
    async fn a_two_dataset_delete_previews_what_each_dataset_reports() {
        let (svc, storage, db, graph_db, _vector_db) = make_service_with_graph_vector().await;
        let owner = Uuid::new_v4();
        let (first, a1) = seed_dataset_with_data(&db, &storage, owner, "first_ds").await;
        let (second, a2) = seed_dataset_with_data(&db, &storage, owner, "second_ds").await;
        let (keeps, kept) = seed_dataset_with_data(&db, &storage, Uuid::new_v4(), "keeps").await;
        let (shared, own) = (Uuid::new_v4(), Uuid::new_v4());
        let edge = (shared, "mentions", own);
        for (dataset, data, slug) in [
            (first, a1, shared),
            (keeps, kept, shared),
            (second, a2, own),
        ] {
            seed_provenance_nodes(
                &db,
                dataset,
                data,
                owner,
                &[slug],
                "Entity",
                serde_json::json!([]),
            )
            .await;
        }
        ops::graph_storage::upsert_edges(&db, &[edge_row(owner, first, a1, edge, true)])
            .await
            .unwrap();
        seed_graph(&graph_db, &[shared, own], &[edge]).await;

        let preview = svc
            .preview_datasets_by_id(&[first, second])
            .await
            .expect("preview should succeed");
        let result = svc
            .execute_datasets_by_id(&[first, second], DeleteMode::Soft, false)
            .await
            .expect("execute should succeed");

        assert_eq!(result.deleted_graph_edges, 0);
        assert_eq!(preview.graph_edges_to_delete, result.deleted_graph_edges);
    }

    /// Without a graph database a delete removes no graph edge and reports
    /// none; its preview predicts none either, for a dataset and an item.
    #[tokio::test]
    async fn without_a_graph_database_no_edge_is_previewed_or_reported() {
        for item_scope in [false, true] {
            let (svc, storage, db) = make_service().await;
            let owner = Uuid::new_v4();
            let (dataset_id, a1, _, _) =
                seed_edge_count_graph(&db, &storage, &MockGraphDB::new(), owner, false).await;
            let scope = if item_scope {
                DeleteScope::DataInDataset {
                    dataset_id,
                    data_id: a1,
                    delete_dataset_if_empty: false,
                }
            } else {
                DeleteScope::DatasetById { dataset_id }
            };
            let request = DeleteRequest {
                scope,
                mode: DeleteMode::Soft,
                memory_only: false,
            };

            let preview = svc.preview(&request).await.expect("preview should succeed");
            let result = svc.execute(&request).await.expect("execute should succeed");

            assert_eq!(result.deleted_graph_edges, 0, "item scope {item_scope}");
            assert_eq!(preview.graph_edges_to_delete, 0, "item scope {item_scope}");
        }
    }

    /// A memory-only forget of a dataset reports the edges its graph cleanup
    /// removed, like the full delete.
    #[tokio::test]
    async fn a_memory_only_forget_counts_the_graph_edges_it_removes() {
        let (svc, storage, db, graph_db, _vector_db) = make_service_with_graph_vector().await;
        let owner = Uuid::new_v4();
        seed_edge_count_graph(&db, &storage, &graph_db, owner, false).await;
        let request = DeleteRequest {
            scope: DeleteScope::Dataset {
                owner_id: owner,
                dataset_name: "edges_ds".to_string(),
                tenant_id: None,
            },
            mode: DeleteMode::Soft,
            memory_only: true,
        };

        let preview = svc.preview(&request).await.expect("preview should succeed");
        let before = graph_db.edge_count();
        let result = svc.execute(&request).await.expect("execute should succeed");
        assert_eq!(result.deleted_graph_edges, 2);
        assert_eq!(result.deleted_graph_edges, preview.graph_edges_to_delete);
        assert_eq!(before - graph_db.edge_count(), result.deleted_graph_edges);
    }

    /// The edge count survives a [`DeleteError::Partial`]: the completed
    /// datasets' sum carries it.
    #[test]
    fn the_result_sum_carries_the_graph_edge_count() {
        let mut total = DeleteResult {
            deleted_graph_edges: 2,
            ..DeleteResult::default()
        };
        total += DeleteResult {
            deleted_graph_edges: 3,
            ..DeleteResult::default()
        };
        assert_eq!(total.deleted_graph_edges, 5);
        let mut preview = DeletePreview {
            graph_edges_to_delete: 1,
            ..DeletePreview::default()
        };
        preview += DeletePreview {
            graph_edges_to_delete: 4,
            ..DeletePreview::default()
        };
        assert_eq!(preview.graph_edges_to_delete, 5);
    }

    /// A result or preview serialized before the edge counts existed still
    /// deserializes, with 0 edges.
    #[test]
    fn a_result_without_the_edge_count_deserializes() {
        let result: DeleteResult = serde_json::from_value(serde_json::json!({
            "deleted_datasets": 1, "deleted_dataset_links": 0, "deleted_data": 0,
            "deleted_storage_files": 0, "deleted_graph_nodes": 0,
            "deleted_vector_points": 0, "deleted_provenance_nodes": 0,
            "deleted_provenance_edges": 0, "deleted_orphan_entities": 0,
            "deleted_orphan_entity_types": 0, "deleted_orphan_edge_types": 0,
            "deleted_pipeline_runs": 0, "cleared_pipeline_statuses": 0,
            "deleted_search_queries": 0, "pruned_sessions": false, "warnings": []
        }))
        .unwrap();
        assert_eq!(result.deleted_graph_edges, 0);
        let preview: DeletePreview = serde_json::from_value(serde_json::json!({
            "datasets_to_delete": 1, "dataset_links_to_delete": 0, "data_to_delete": 0,
            "storage_files_to_delete": 0, "graph_nodes_to_delete": 0,
            "vector_points_to_delete": 0, "provenance_nodes_to_delete": 0,
            "provenance_edges_to_delete": 0, "search_queries_to_delete": 0,
            "orphaned_edge_types_to_delete": 0
        }))
        .unwrap();
        assert_eq!(preview.graph_edges_to_delete, 0);
    }

    #[tokio::test]
    async fn delete_dataset_cleans_vector_points() {
        let (svc, storage, db, _graph_db, vector_db) = make_service_with_graph_vector().await;
        let owner = Uuid::new_v4();
        let (dataset_id, data_id) = seed_dataset_with_data(&db, &storage, owner, "vector_ds").await;

        // Seed provenance nodes
        let slug1 = Uuid::new_v4();
        seed_provenance_nodes(
            &db,
            dataset_id,
            data_id,
            owner,
            &[slug1],
            "Entity",
            serde_json::json!(["name"]),
        )
        .await;

        // Create collection and index a point
        vector_db
            .create_collection("Entity", "name", 3)
            .await
            .unwrap();
        let point = cognee_vector::VectorPoint::new(slug1, vec![1.0, 0.0, 0.0]);
        vector_db
            .index_points("Entity", "name", &[point])
            .await
            .unwrap();
        assert_eq!(
            vector_db.collection_size("Entity", "name").await.unwrap(),
            1
        );

        // Execute delete
        let result = svc
            .execute(&DeleteRequest {
                scope: DeleteScope::Dataset {
                    owner_id: owner,
                    dataset_name: "vector_ds".to_string(),
                    tenant_id: None,
                },
                mode: DeleteMode::Soft,
                memory_only: false,
            })
            .await
            .expect("execute should succeed");

        assert_eq!(result.deleted_datasets, 1);
        assert_eq!(result.deleted_vector_points, 1);
        assert_eq!(
            vector_db.collection_size("Entity", "name").await.unwrap(),
            0,
            "vector point should be removed"
        );
    }

    #[tokio::test]
    async fn delete_all_wipes_graph_and_vector() {
        let (svc, storage, db, graph_db, vector_db) = make_service_with_graph_vector().await;
        let owner = Uuid::new_v4();
        seed_dataset_with_data(&db, &storage, owner, "all_ds").await;

        // Add some data to graph and vector
        graph_db
            .add_node_raw(serde_json::json!({"id": "node1", "name": "Alice"}))
            .await
            .unwrap();
        vector_db
            .create_collection("Entity", "name", 3)
            .await
            .unwrap();
        let point = cognee_vector::VectorPoint::new(Uuid::new_v4(), vec![1.0, 0.0, 0.0]);
        vector_db
            .index_points("Entity", "name", &[point])
            .await
            .unwrap();

        // Execute delete all
        let result = svc
            .execute(&DeleteRequest {
                scope: DeleteScope::All,
                mode: DeleteMode::Soft,
                memory_only: false,
            })
            .await
            .expect("execute should succeed");

        assert_eq!(result.deleted_datasets, 1);
        assert!(
            graph_db.is_empty().await.unwrap(),
            "graph should be completely wiped"
        );
        assert!(
            !vector_db.has_collection("Entity", "name").await.unwrap(),
            "vector collection should be deleted"
        );
    }

    /// A backend that keeps the trait's default `list_collections`, which
    /// lists nothing, so the store-wide wipe has to name collections itself.
    struct UnlistedVectorDb(MockVectorDB);

    #[async_trait::async_trait]
    impl VectorDB for UnlistedVectorDb {
        async fn create_collection(
            &self,
            data_type: &str,
            field_name: &str,
            dimension: usize,
        ) -> cognee_vector::VectorDBResult<()> {
            self.0
                .create_collection(data_type, field_name, dimension)
                .await
        }
        async fn has_collection(
            &self,
            data_type: &str,
            field_name: &str,
        ) -> cognee_vector::VectorDBResult<bool> {
            self.0.has_collection(data_type, field_name).await
        }
        async fn index_points(
            &self,
            data_type: &str,
            field_name: &str,
            points: &[cognee_vector::VectorPoint],
        ) -> cognee_vector::VectorDBResult<()> {
            self.0.index_points(data_type, field_name, points).await
        }
        async fn search_similar(
            &self,
            data_type: &str,
            field_name: &str,
            query: &[f32],
            limit: usize,
        ) -> cognee_vector::VectorDBResult<Vec<cognee_vector::SearchResult>> {
            self.0
                .search_similar(data_type, field_name, query, limit)
                .await
        }
        async fn delete_collection(
            &self,
            data_type: &str,
            field_name: &str,
        ) -> cognee_vector::VectorDBResult<()> {
            self.0.delete_collection(data_type, field_name).await
        }
        async fn retrieve(
            &self,
            data_type: &str,
            field_name: &str,
            ids: &[Uuid],
        ) -> cognee_vector::VectorDBResult<Vec<cognee_vector::SearchResult>> {
            self.0.retrieve(data_type, field_name, ids).await
        }
        async fn collection_size(
            &self,
            data_type: &str,
            field_name: &str,
        ) -> cognee_vector::VectorDBResult<usize> {
            self.0.collection_size(data_type, field_name).await
        }
    }

    /// On a backend that cannot list its collections, the store-wide wipe
    /// still drops a runtime graph schema's `{Model}_{field}` collection: the
    /// ownership ledger names it even though the fixed fallback list cannot.
    #[tokio::test]
    async fn delete_all_drops_ledger_named_collections_on_an_unlisted_backend() {
        let db = connect("sqlite::memory:").await.unwrap();
        initialize(&db).await.unwrap();
        let db = Arc::new(db);
        let storage = Arc::new(MockStorage::new());
        let vector_db = Arc::new(UnlistedVectorDb(MockVectorDB::new()));
        let svc = DeleteService::new(
            storage.clone() as Arc<dyn StorageTrait>,
            db.clone() as Arc<dyn DeleteDb>,
        )
        .with_graph_db(Arc::new(MockGraphDB::new()) as Arc<dyn GraphDBTrait>)
        .with_vector_db(vector_db.clone() as Arc<dyn VectorDB>);
        let owner = Uuid::new_v4();
        let (dataset_id, data_id) = seed_dataset_with_data(&db, &storage, owner, "custom_ds").await;
        let slug = Uuid::new_v4();
        seed_provenance_nodes(
            &db,
            dataset_id,
            data_id,
            owner,
            &[slug],
            "Company",
            serde_json::json!(["name"]),
        )
        .await;
        for (data_type, field) in [("Company", "name"), ("Entity", "name")] {
            vector_db
                .create_collection(data_type, field, 3)
                .await
                .unwrap();
            vector_db
                .index_points(
                    data_type,
                    field,
                    &[cognee_vector::VectorPoint::new(slug, vec![1.0, 0.0, 0.0])],
                )
                .await
                .unwrap();
        }
        assert!(vector_db.list_collections().await.unwrap().is_empty());

        svc.execute(&DeleteRequest {
            scope: DeleteScope::All,
            mode: DeleteMode::Soft,
            memory_only: false,
        })
        .await
        .expect("execute should succeed");

        for (data_type, field) in [("Company", "name"), ("Entity", "name")] {
            assert!(
                !vector_db.has_collection(data_type, field).await.unwrap(),
                "{data_type}_{field} should be dropped"
            );
        }
    }

    #[tokio::test]
    async fn delete_all_reports_provenance_backed_graph_and_vector_counts() {
        let (svc, storage, db, _graph_db, vector_db) = make_service_with_graph_vector().await;
        let owner = Uuid::new_v4();
        let (dataset_id, data_id) =
            seed_dataset_with_data(&db, &storage, owner, "all_counts_ds").await;

        let node_slugs = [Uuid::new_v4(), Uuid::new_v4()];
        seed_provenance_nodes(
            &db,
            dataset_id,
            data_id,
            owner,
            &node_slugs,
            "Entity",
            serde_json::json!(["name", "description"]),
        )
        .await;

        let edge_slug = Uuid::new_v4();
        seed_provenance_edges(&db, dataset_id, data_id, owner, &[edge_slug], "knows").await;
        // The edge's EdgeType point exists; only existing points count.
        vector_db
            .create_collection(EDGE_TYPE_DATA_TYPE, EDGE_TYPE_FIELD, 3)
            .await
            .unwrap();
        vector_db
            .index_points(
                EDGE_TYPE_DATA_TYPE,
                EDGE_TYPE_FIELD,
                &[cognee_vector::VectorPoint::new(
                    EdgeType::deterministic_id("knows"),
                    vec![1.0, 0.0, 0.0],
                )],
            )
            .await
            .unwrap();

        let request = DeleteRequest {
            scope: DeleteScope::All,
            mode: DeleteMode::Soft,
            memory_only: false,
        };

        let preview = svc.preview(&request).await.expect("preview should succeed");
        assert_eq!(preview.graph_nodes_to_delete, 2);
        // 2 nodes x 2 indexed fields + 1 EdgeType point. The edge has no
        // `Triplet_text` point (cognify no longer writes them), so none is
        // counted.
        assert_eq!(preview.vector_points_to_delete, 5);
        assert_eq!(preview.provenance_nodes_to_delete, 2);
        assert_eq!(preview.provenance_edges_to_delete, 1);

        let result = svc.execute(&request).await.expect("execute should succeed");
        assert_eq!(result.deleted_graph_nodes, preview.graph_nodes_to_delete);
        assert_eq!(
            result.deleted_vector_points,
            preview.vector_points_to_delete
        );
        assert_eq!(
            result.deleted_provenance_nodes,
            preview.provenance_nodes_to_delete
        );
        assert_eq!(
            result.deleted_provenance_edges,
            preview.provenance_edges_to_delete
        );
    }

    #[tokio::test]
    async fn delete_without_graph_db_emits_warning() {
        let (svc, storage, db) = make_service().await;
        let owner = Uuid::new_v4();
        let (dataset_id, data_id) =
            seed_dataset_with_data(&db, &storage, owner, "no_graph_ds").await;

        // Seed provenance so there IS something to clean up
        let slug = Uuid::new_v4();
        seed_provenance_nodes(
            &db,
            dataset_id,
            data_id,
            owner,
            &[slug],
            "Entity",
            serde_json::json!(["name"]),
        )
        .await;

        let result = svc
            .execute(&DeleteRequest {
                scope: DeleteScope::Dataset {
                    owner_id: owner,
                    dataset_name: "no_graph_ds".to_string(),
                    tenant_id: None,
                },
                mode: DeleteMode::Soft,
                memory_only: false,
            })
            .await
            .expect("execute should succeed");

        assert!(
            result
                .warnings
                .iter()
                .any(|w| w.contains("Graph DB not configured")),
            "should warn about missing graph DB, got: {:?}",
            result.warnings
        );
        assert!(
            result
                .warnings
                .iter()
                .any(|w| w.contains("Vector DB not configured")),
            "should warn about missing vector DB, got: {:?}",
            result.warnings
        );
    }

    /// The undescribed-edge case: with no `edge_text` attribute the retrieval
    /// text falls back to the relationship name, so the swept id is the one the
    /// pre-fix code computed. Kept explicit so the fallback stays pinned
    /// alongside `delete_dataset_cleans_described_edge_vector_points`.
    #[tokio::test]
    async fn delete_dataset_cleans_edge_vector_points() {
        let (svc, storage, db, _graph_db, vector_db) = make_service_with_graph_vector().await;
        let owner = Uuid::new_v4();
        let (dataset_id, data_id) = seed_dataset_with_data(&db, &storage, owner, "edge_ds").await;

        // Seed provenance edges
        let source_id = Uuid::new_v4();
        let target_id = Uuid::new_v4();
        let relationship_name = "knows";
        let triplet_id = Triplet::new(
            source_id,
            target_id,
            relationship_name.to_string(),
            String::new(),
        )
        .id;
        ops::graph_storage::upsert_edges(
            &db,
            &[per_document_row(GraphEdge {
                id: Uuid::new_v4(),
                slug: triplet_id,
                user_id: owner,
                data_id,
                dataset_id,
                pipeline_run_id: None,
                source_node_id: source_id,
                destination_node_id: target_id,
                relationship_name: relationship_name.to_string(),
                label: None,
                attributes: None,
                created_at: chrono::Utc::now(),
            })],
        )
        .await
        .unwrap();

        // Create EdgeType and Triplet collections and index points
        vector_db
            .create_collection("EdgeType", "relationship_name", 3)
            .await
            .unwrap();
        vector_db
            .create_collection("Triplet", "text", 3)
            .await
            .unwrap();

        let et_point = cognee_vector::VectorPoint::new(
            EdgeType::deterministic_id(relationship_name),
            vec![1.0, 0.0, 0.0],
        );
        vector_db
            .index_points("EdgeType", "relationship_name", &[et_point])
            .await
            .unwrap();
        let triplet_point = cognee_vector::VectorPoint::new(triplet_id, vec![0.0, 1.0, 0.0]);
        vector_db
            .index_points("Triplet", "text", &[triplet_point])
            .await
            .unwrap();

        // Execute delete
        let result = svc
            .execute(&DeleteRequest {
                scope: DeleteScope::Dataset {
                    owner_id: owner,
                    dataset_name: "edge_ds".to_string(),
                    tenant_id: None,
                },
                mode: DeleteMode::Soft,
                memory_only: false,
            })
            .await
            .expect("execute should succeed");

        assert_eq!(result.deleted_datasets, 1);
        // The edge's EdgeType point plus its seeded legacy Triplet point = 2
        assert_eq!(result.deleted_vector_points, 2);
        assert_eq!(
            vector_db
                .collection_size("EdgeType", "relationship_name")
                .await
                .unwrap(),
            0,
            "EdgeType vector point should be removed"
        );
        assert_eq!(
            vector_db.collection_size("Triplet", "text").await.unwrap(),
            0,
            "Triplet vector point should be removed"
        );
    }

    /// An edge with no retrieval text at all has no `EdgeType` point, and the
    /// preview must say so.
    ///
    /// A malformed extraction can yield an edge with a blank relationship name
    /// and no `edge_text`; cognify writes no `EdgeType` DataPoint for it, so
    /// neither side may claim one. Nor does it have a `Triplet_text` point:
    /// cognify no longer writes them (SDK-1115), and none was seeded. The
    /// counters are asserted equal *and* pinned to 0 — equality alone would
    /// also hold if both sides counted a point that does not exist.
    #[tokio::test]
    async fn preview_and_execution_agree_on_an_edge_with_no_retrieval_text() {
        let (svc, storage, db, _graph_db, _vector_db) = make_service_with_graph_vector().await;
        let owner = Uuid::new_v4();
        let (dataset_id, data_id) =
            seed_dataset_with_data(&db, &storage, owner, "textless_edge_ds").await;

        seed_provenance_edges(&db, dataset_id, data_id, owner, &[Uuid::new_v4()], "").await;

        let request = DeleteRequest {
            scope: DeleteScope::All,
            mode: DeleteMode::Soft,
            memory_only: false,
        };

        let preview = svc.preview(&request).await.expect("preview should succeed");
        assert_eq!(
            preview.vector_points_to_delete, 0,
            "a textless edge with no legacy Triplet point has no vector point"
        );

        let result = svc.execute(&request).await.expect("execute should succeed");
        assert_eq!(
            result.deleted_vector_points, preview.vector_points_to_delete,
            "the preview must not promise an EdgeType point the sweep never issues"
        );
    }

    /// Seed `count` provenance edges named `relationship_name` and return them,
    /// so a test can derive each edge's legacy `Triplet_text` point id.
    async fn seed_edges_returning(
        db: &cognee_database::DatabaseConnection,
        dataset_id: Uuid,
        data_id: Uuid,
        owner_id: Uuid,
        count: usize,
        relationship_name: &str,
    ) -> Vec<GraphEdge> {
        let edges: Vec<GraphEdge> = (0..count)
            .map(|_| {
                per_document_row(GraphEdge {
                    id: Uuid::new_v4(),
                    slug: Uuid::new_v4(),
                    user_id: owner_id,
                    data_id,
                    dataset_id,
                    pipeline_run_id: None,
                    source_node_id: Uuid::new_v4(),
                    destination_node_id: Uuid::new_v4(),
                    relationship_name: relationship_name.to_string(),
                    label: None,
                    attributes: None,
                    created_at: chrono::Utc::now(),
                })
            })
            .collect();
        ops::graph_storage::upsert_edges(db, &edges).await.unwrap();
        edges
    }

    /// Index a legacy `Triplet_text` point for each of `edges`.
    async fn seed_legacy_triplet_points(vector_db: &MockVectorDB, edges: &[GraphEdge]) {
        vector_db
            .create_collection(TRIPLET_DATA_TYPE, TRIPLET_FIELD, 3)
            .await
            .unwrap();
        let points: Vec<cognee_vector::VectorPoint> = edges
            .iter()
            .map(|edge| {
                cognee_vector::VectorPoint::new(triplet_vector_id(edge), vec![0.0, 1.0, 0.0])
            })
            .collect();
        vector_db
            .index_points(TRIPLET_DATA_TYPE, TRIPLET_FIELD, &points)
            .await
            .unwrap();
    }

    /// A dataset delete counts a legacy `Triplet_text` point only when it
    /// exists — in the preview and in the run (SDK-1039 part E).
    ///
    /// Three edges, of which only one still has a `Triplet_text` point: the
    /// old code counted one point per edge in both places. The edges have no
    /// retrieval text, so no `EdgeType` point muddies the count.
    #[tokio::test]
    async fn dataset_delete_counts_only_existing_triplet_points() {
        let (svc, storage, db, _graph_db, vector_db) = make_service_with_graph_vector().await;
        let owner = Uuid::new_v4();
        let (dataset_id, data_id) =
            seed_dataset_with_data(&db, &storage, owner, "legacy_triplet_ds").await;
        let edges = seed_edges_returning(&db, dataset_id, data_id, owner, 3, "").await;
        seed_legacy_triplet_points(&vector_db, &edges[..1]).await;

        let request = DeleteRequest {
            scope: DeleteScope::Dataset {
                owner_id: owner,
                dataset_name: "legacy_triplet_ds".to_string(),
                tenant_id: None,
            },
            mode: DeleteMode::Soft,
            memory_only: false,
        };

        let preview = svc.preview(&request).await.expect("preview should succeed");
        assert_eq!(
            preview.vector_points_to_delete, 1,
            "only the one existing Triplet point counts"
        );

        let result = svc.execute(&request).await.expect("execute should succeed");
        assert_eq!(
            result.deleted_vector_points, preview.vector_points_to_delete,
            "preview and run must count the same Triplet points"
        );
        assert_eq!(
            vector_db
                .collection_size(TRIPLET_DATA_TYPE, TRIPLET_FIELD)
                .await
                .unwrap(),
            0,
            "the existing legacy Triplet point must still be deleted"
        );
    }

    /// How the `EdgeType` store is seeded for the count tests below.
    #[derive(Clone, Copy)]
    enum EdgeTypeStore {
        /// No `EdgeType_relationship_name` collection.
        NoCollection,
        /// The collection exists but holds no point.
        EmptyCollection,
        /// The collection holds the point of the edges' shared text.
        PointPresent,
    }

    /// Three text-bearing edges sharing one retrieval text, deleted through
    /// `scope_for(owner)`: returns `(previewed, deleted, points left)`.
    async fn edge_type_counts(
        store: EdgeTypeStore,
        all_scope: bool,
    ) -> (usize, usize, Option<usize>) {
        let (svc, storage, db, _graph_db, vector_db) = make_service_with_graph_vector().await;
        let owner = Uuid::new_v4();
        let (dataset_id, data_id) =
            seed_dataset_with_data(&db, &storage, owner, "edge_type_count_ds").await;
        seed_edges_returning(&db, dataset_id, data_id, owner, 3, "is_a").await;
        if !matches!(store, EdgeTypeStore::NoCollection) {
            vector_db
                .create_collection(EDGE_TYPE_DATA_TYPE, EDGE_TYPE_FIELD, 3)
                .await
                .unwrap();
        }
        if matches!(store, EdgeTypeStore::PointPresent) {
            let point = cognee_vector::VectorPoint::new(
                EdgeType::deterministic_id("is_a"),
                vec![1.0, 0.0, 0.0],
            );
            vector_db
                .index_points(EDGE_TYPE_DATA_TYPE, EDGE_TYPE_FIELD, &[point])
                .await
                .unwrap();
        }
        let scope = if all_scope {
            DeleteScope::All
        } else {
            DeleteScope::Dataset {
                owner_id: owner,
                dataset_name: "edge_type_count_ds".to_string(),
                tenant_id: None,
            }
        };
        let request = DeleteRequest {
            scope,
            mode: DeleteMode::Soft,
            memory_only: false,
        };
        let preview = svc.preview(&request).await.expect("preview should succeed");
        let result = svc.execute(&request).await.expect("execute should succeed");
        let left = vector_db
            .collection_size(EDGE_TYPE_DATA_TYPE, EDGE_TYPE_FIELD)
            .await
            .ok();
        (
            preview.vector_points_to_delete,
            result.deleted_vector_points,
            left,
        )
    }

    /// Text-bearing edges with no `EdgeType` collection: nothing to delete,
    /// so the preview and the run both report 0 (they used to say 3 and 0).
    #[tokio::test]
    async fn edge_type_count_is_zero_without_the_collection() {
        for all_scope in [false, true] {
            let (previewed, deleted, _) =
                edge_type_counts(EdgeTypeStore::NoCollection, all_scope).await;
            assert_eq!((previewed, deleted), (0, 0), "all_scope={all_scope}");
        }
    }

    /// Three edges sharing one text are one point: preview == run == 1, and
    /// the point is gone.
    #[tokio::test]
    async fn edge_type_count_dedups_edges_sharing_a_text() {
        for all_scope in [false, true] {
            let (previewed, deleted, left) =
                edge_type_counts(EdgeTypeStore::PointPresent, all_scope).await;
            assert_eq!((previewed, deleted), (1, 1), "all_scope={all_scope}");
            // The whole-store wipe drops the collection instead (no size).
            assert!(matches!(left, Some(0) | None), "all_scope={all_scope}");
        }
    }

    /// The collection exists but the point was never written: 0 == 0.
    #[tokio::test]
    async fn edge_type_count_is_zero_when_the_point_is_absent() {
        for all_scope in [false, true] {
            let (previewed, deleted, _) =
                edge_type_counts(EdgeTypeStore::EmptyCollection, all_scope).await;
            assert_eq!((previewed, deleted), (0, 0), "all_scope={all_scope}");
        }
    }

    /// Two datasets whose edges share one retrieval text share one point in
    /// the shared store. Deleting both (`User` previews them together and
    /// runs them one by one; `All` reports the counted set) counts it once.
    #[tokio::test]
    async fn edge_type_point_shared_by_two_datasets_counts_once() {
        for all_scope in [false, true] {
            let (svc, storage, db, _graph_db, vector_db) = make_service_with_graph_vector().await;
            let owner = Uuid::new_v4();
            for name in ["shared_text_a", "shared_text_b"] {
                let (dataset_id, data_id) =
                    seed_dataset_with_data(&db, &storage, owner, name).await;
                seed_edges_returning(&db, dataset_id, data_id, owner, 2, "is_a").await;
            }
            vector_db
                .create_collection(EDGE_TYPE_DATA_TYPE, EDGE_TYPE_FIELD, 3)
                .await
                .unwrap();
            vector_db
                .index_points(
                    EDGE_TYPE_DATA_TYPE,
                    EDGE_TYPE_FIELD,
                    &[cognee_vector::VectorPoint::new(
                        EdgeType::deterministic_id("is_a"),
                        vec![1.0, 0.0, 0.0],
                    )],
                )
                .await
                .unwrap();
            let scope = if all_scope {
                DeleteScope::All
            } else {
                DeleteScope::User {
                    owner_id: owner,
                    tenant_id: None,
                }
            };
            let request = DeleteRequest {
                scope,
                mode: DeleteMode::Soft,
                memory_only: false,
            };
            let preview = svc.preview(&request).await.expect("preview should succeed");
            let result = svc.execute(&request).await.expect("execute should succeed");
            assert_eq!(
                (
                    preview.vector_points_to_delete,
                    result.deleted_vector_points
                ),
                (1, 1),
                "all_scope={all_scope}"
            );
        }
    }

    /// A [`DatasetStorageLifecycle`] whose drops always succeed.
    struct DroppingStorage;

    #[async_trait::async_trait]
    impl DatasetStorageLifecycle for DroppingStorage {
        async fn drop_dataset_storage(
            &self,
            _dataset_id: Uuid,
        ) -> Result<bool, cognee_database::DatabaseError> {
            Ok(true)
        }
        async fn drop_all_dataset_storage(&self) -> Result<usize, cognee_database::DatabaseError> {
            Ok(0)
        }
    }

    /// Per-dataset storage: each dataset's store is dropped whole, unprobed.
    /// Edges are no longer embedded (SDK-2041), so their rows count no
    /// `EdgeType` point, in the preview or the run: it used to count one per
    /// distinct text and dataset (2 here) for points cognify no longer writes.
    #[tokio::test]
    async fn per_dataset_storage_counts_no_edge_type_points() {
        let (svc, storage, db, _graph_db, _vector_db) = make_service_with_graph_vector().await;
        let svc = svc.with_dataset_storage(Arc::new(DroppingStorage));
        let owner = Uuid::new_v4();
        for name in ["own_store_a", "own_store_b"] {
            let (dataset_id, data_id) = seed_dataset_with_data(&db, &storage, owner, name).await;
            seed_edges_returning(&db, dataset_id, data_id, owner, 3, "is_a").await;
        }
        let request = DeleteRequest {
            scope: DeleteScope::User {
                owner_id: owner,
                tenant_id: None,
            },
            mode: DeleteMode::Soft,
            memory_only: false,
        };
        let preview = svc.preview(&request).await.expect("preview should succeed");
        let result = svc.execute(&request).await.expect("execute should succeed");
        assert_eq!(
            (
                preview.vector_points_to_delete,
                result.deleted_vector_points
            ),
            (0, 0)
        );
    }

    /// The data-scoped run counts an `EdgeType` point only when it exists:
    /// absent → 0 (it used to report the requested id), present → 1 and gone.
    #[tokio::test]
    async fn data_scoped_run_counts_only_an_existing_edge_type_point() {
        for present in [false, true] {
            let (svc, storage, db, _graph_db, vector_db) = make_service_with_graph_vector().await;
            let owner = Uuid::new_v4();
            let (dataset_id, data_id) =
                seed_dataset_with_data(&db, &storage, owner, "data_edge_type_ds").await;
            seed_edges_returning(&db, dataset_id, data_id, owner, 2, "is_a").await;
            vector_db
                .create_collection(EDGE_TYPE_DATA_TYPE, EDGE_TYPE_FIELD, 3)
                .await
                .unwrap();
            if present {
                vector_db
                    .index_points(
                        EDGE_TYPE_DATA_TYPE,
                        EDGE_TYPE_FIELD,
                        &[cognee_vector::VectorPoint::new(
                            EdgeType::deterministic_id("is_a"),
                            vec![1.0, 0.0, 0.0],
                        )],
                    )
                    .await
                    .unwrap();
            }
            let request = DeleteRequest {
                scope: DeleteScope::DataInDataset {
                    dataset_id,
                    data_id,
                    delete_dataset_if_empty: false,
                },
                mode: DeleteMode::Soft,
                memory_only: false,
            };
            let result = svc.execute(&request).await.expect("execute should succeed");
            assert_eq!(
                result.deleted_vector_points,
                usize::from(present),
                "present={present}"
            );
            let left = vector_db
                .collection_size(EDGE_TYPE_DATA_TYPE, EDGE_TYPE_FIELD)
                .await
                .unwrap();
            assert_eq!(left, 0, "present={present}");
        }
    }

    /// A failed `EdgeType` probe fails the run (the point cannot be deleted
    /// unseen) and degrades the preview to counting none, with no error.
    #[tokio::test]
    async fn edge_type_probe_failure_fails_the_run_and_zeroes_the_preview() {
        let (svc, storage, db, _graph_db, vector_db) = make_service_with_graph_vector().await;
        let owner = Uuid::new_v4();
        let (dataset_id, data_id) =
            seed_dataset_with_data(&db, &storage, owner, "probe_fail_ds").await;
        seed_edges_returning(&db, dataset_id, data_id, owner, 1, "is_a").await;
        vector_db
            .create_collection(EDGE_TYPE_DATA_TYPE, EDGE_TYPE_FIELD, 3)
            .await
            .unwrap();
        vector_db.set_retrieve_error("injected retrieve failure");
        let request = DeleteRequest {
            scope: DeleteScope::Dataset {
                owner_id: owner,
                dataset_name: "probe_fail_ds".to_string(),
                tenant_id: None,
            },
            mode: DeleteMode::Soft,
            memory_only: false,
        };
        let preview = svc.preview(&request).await.expect("preview degrades");
        assert_eq!(preview.vector_points_to_delete, 0);
        let error = svc.execute(&request).await.expect_err("run must fail");
        assert!(
            matches!(&error, DeleteError::VectorCleanup(msg) if msg.contains("EdgeType_relationship_name")),
            "{error:?}"
        );
    }

    /// With no `Triplet_text` collection at all — every store cognify writes
    /// now — a dataset delete counts no Triplet point, previewed or run.
    #[tokio::test]
    async fn dataset_delete_without_triplet_collection_counts_no_triplet_points() {
        let (svc, storage, db, _graph_db, vector_db) = make_service_with_graph_vector().await;
        let owner = Uuid::new_v4();
        let (dataset_id, data_id) =
            seed_dataset_with_data(&db, &storage, owner, "no_triplet_ds").await;
        seed_edges_returning(&db, dataset_id, data_id, owner, 2, "").await;
        assert!(
            !vector_db
                .has_collection(TRIPLET_DATA_TYPE, TRIPLET_FIELD)
                .await
                .unwrap()
        );

        let request = DeleteRequest {
            scope: DeleteScope::Dataset {
                owner_id: owner,
                dataset_name: "no_triplet_ds".to_string(),
                tenant_id: None,
            },
            mode: DeleteMode::Soft,
            memory_only: false,
        };

        let preview = svc.preview(&request).await.expect("preview should succeed");
        assert_eq!(
            preview.vector_points_to_delete, 0,
            "textless edges with no Triplet collection have no vector point"
        );
        let result = svc.execute(&request).await.expect("execute should succeed");
        assert_eq!(result.deleted_vector_points, 0);
    }

    /// The store-wide delete counts through the same ledger helper, so an
    /// existing legacy `Triplet_text` point is counted once, and a missing one
    /// not at all, in both the preview and the run.
    #[tokio::test]
    async fn delete_all_counts_only_existing_triplet_points() {
        let (svc, storage, db, _graph_db, vector_db) = make_service_with_graph_vector().await;
        let owner = Uuid::new_v4();
        let (dataset_id, data_id) =
            seed_dataset_with_data(&db, &storage, owner, "all_legacy_triplet_ds").await;
        let edges = seed_edges_returning(&db, dataset_id, data_id, owner, 2, "").await;
        seed_legacy_triplet_points(&vector_db, &edges[1..]).await;

        let request = DeleteRequest {
            scope: DeleteScope::All,
            mode: DeleteMode::Soft,
            memory_only: false,
        };
        let preview = svc.preview(&request).await.expect("preview should succeed");
        assert_eq!(preview.vector_points_to_delete, 1);
        let result = svc.execute(&request).await.expect("execute should succeed");
        assert_eq!(result.deleted_vector_points, 1);
    }

    /// A store whose legacy `Triplet_text` lookup (`fail_retrieve`) or delete
    /// (`fail_delete`) fails; every other collection works.
    struct FailingTripletVectorDb {
        inner: MockVectorDB,
        fail_retrieve: bool,
        fail_delete: bool,
    }

    impl FailingTripletVectorDb {
        fn is_triplet(data_type: &str, field_name: &str) -> bool {
            data_type == TRIPLET_DATA_TYPE && field_name == TRIPLET_FIELD
        }
    }

    #[async_trait::async_trait]
    impl VectorDB for FailingTripletVectorDb {
        async fn create_collection(
            &self,
            data_type: &str,
            field_name: &str,
            dimension: usize,
        ) -> cognee_vector::VectorDBResult<()> {
            self.inner
                .create_collection(data_type, field_name, dimension)
                .await
        }
        async fn has_collection(
            &self,
            data_type: &str,
            field_name: &str,
        ) -> cognee_vector::VectorDBResult<bool> {
            self.inner.has_collection(data_type, field_name).await
        }
        async fn index_points(
            &self,
            data_type: &str,
            field_name: &str,
            points: &[cognee_vector::VectorPoint],
        ) -> cognee_vector::VectorDBResult<()> {
            self.inner.index_points(data_type, field_name, points).await
        }
        async fn search_similar(
            &self,
            data_type: &str,
            field_name: &str,
            query: &[f32],
            limit: usize,
        ) -> cognee_vector::VectorDBResult<Vec<cognee_vector::SearchResult>> {
            self.inner
                .search_similar(data_type, field_name, query, limit)
                .await
        }
        async fn delete_collection(
            &self,
            data_type: &str,
            field_name: &str,
        ) -> cognee_vector::VectorDBResult<()> {
            self.inner.delete_collection(data_type, field_name).await
        }
        async fn delete_points(
            &self,
            data_type: &str,
            field_name: &str,
            point_ids: &[Uuid],
        ) -> cognee_vector::VectorDBResult<()> {
            if self.fail_delete && Self::is_triplet(data_type, field_name) {
                return Err(cognee_vector::VectorDBError::StorageError(
                    "injected delete failure".to_string(),
                ));
            }
            self.inner
                .delete_points(data_type, field_name, point_ids)
                .await
        }
        async fn retrieve(
            &self,
            data_type: &str,
            field_name: &str,
            ids: &[Uuid],
        ) -> cognee_vector::VectorDBResult<Vec<cognee_vector::SearchResult>> {
            if self.fail_retrieve && Self::is_triplet(data_type, field_name) {
                return Err(cognee_vector::VectorDBError::StorageError(
                    "injected retrieve failure".to_string(),
                ));
            }
            self.inner.retrieve(data_type, field_name, ids).await
        }
        async fn collection_size(
            &self,
            data_type: &str,
            field_name: &str,
        ) -> cognee_vector::VectorDBResult<usize> {
            self.inner.collection_size(data_type, field_name).await
        }
    }

    /// The legacy `Triplet_text` cleanup is best-effort, as in Python
    /// (`delete_from_graph_and_vector.py:108-113` swallows any exception): a
    /// failed lookup or delete leaves a warning, counts no point, and does
    /// not fail the delete or keep the other collections from being cleaned.
    #[tokio::test]
    async fn a_failing_triplet_cleanup_is_a_warning_not_an_error() {
        let edge = GraphEdge {
            id: Uuid::new_v4(),
            slug: Uuid::new_v4(),
            user_id: Uuid::new_v4(),
            data_id: Uuid::new_v4(),
            dataset_id: Uuid::new_v4(),
            pipeline_run_id: None,
            source_node_id: Uuid::new_v4(),
            destination_node_id: Uuid::new_v4(),
            relationship_name: String::new(),
            label: None,
            attributes: None,
            created_at: chrono::Utc::now(),
        };
        let edge_type_id = Uuid::new_v4();
        for (fail_retrieve, fail_delete) in [(true, false), (false, true)] {
            let store = FailingTripletVectorDb {
                inner: MockVectorDB::new(),
                fail_retrieve,
                fail_delete,
            };
            seed_legacy_triplet_points(&store.inner, std::slice::from_ref(&edge)).await;
            store
                .create_collection("EdgeType", "relationship_name", 3)
                .await
                .unwrap();
            store
                .index_points(
                    "EdgeType",
                    "relationship_name",
                    &[cognee_vector::VectorPoint::new(
                        edge_type_id,
                        vec![1.0, 0.0, 0.0],
                    )],
                )
                .await
                .unwrap();
            let store: Arc<dyn VectorDB> = Arc::new(store);

            let (deleted, warnings) = delete_vector_artifacts(
                Some(&store),
                &[],
                std::slice::from_ref(&edge),
                &[edge_type_id],
                false,
            )
            .await
            .expect("a Triplet_text failure must not fail the delete");
            assert_eq!(
                deleted, 1,
                "only the EdgeType point is deleted (retrieve {fail_retrieve}, delete {fail_delete})"
            );
            assert_eq!(warnings.len(), 1, "{warnings:?}");
            assert!(warnings[0].contains("Triplet_text"), "{warnings:?}");
            assert_eq!(
                store
                    .collection_size("EdgeType", "relationship_name")
                    .await
                    .unwrap(),
                0
            );
        }

        let store: Arc<dyn VectorDB> = Arc::new(FailingTripletVectorDb {
            inner: MockVectorDB::new(),
            fail_retrieve: true,
            fail_delete: false,
        });
        store
            .create_collection(TRIPLET_DATA_TYPE, TRIPLET_FIELD, 3)
            .await
            .unwrap();
        assert_eq!(
            edge_point_count(Some(&store), &[], std::slice::from_ref(&edge)).await,
            0,
            "a failed lookup counts no Triplet point, as the run deletes none"
        );
    }

    /// An edge carrying a description must have its `EdgeType` vector removed.
    ///
    /// Cognify derives that point's id from the edge's retrieval text — the
    /// `edge_text` property — while the delete path used to derive it from the
    /// bare relationship name. For any described edge those are different UUIDs,
    /// so the delete targeted a point that was never written and the real one
    /// survived. Nothing collects it later either: no delete sweeps the
    /// `EdgeType` collection as a whole.
    #[tokio::test]
    async fn delete_dataset_cleans_edge_vector_points_for_described_edges() {
        let (svc, storage, db, _graph_db, vector_db) = make_service_with_graph_vector().await;
        let owner = Uuid::new_v4();
        let (dataset_id, data_id) =
            seed_dataset_with_data(&db, &storage, owner, "described_edge_ds").await;

        let source_id = Uuid::new_v4();
        let target_id = Uuid::new_v4();
        let relationship_name = "worked_at";
        // What the LLM put in `Edge.description`, carried through expansion as
        // the `edge_text` property. This, not "worked_at", is what the EdgeType
        // vector id was hashed from.
        let edge_text = "Einstein worked at Princeton";

        let triplet_id = Triplet::new(
            source_id,
            target_id,
            relationship_name.to_string(),
            String::new(),
        )
        .id;

        ops::graph_storage::upsert_edges(
            &db,
            &[per_document_row(GraphEdge {
                id: Uuid::new_v4(),
                slug: triplet_id,
                user_id: owner,
                data_id,
                dataset_id,
                pipeline_run_id: None,
                source_node_id: source_id,
                destination_node_id: target_id,
                relationship_name: relationship_name.to_string(),
                label: Some(relationship_name.to_string()),
                attributes: Some(serde_json::json!({ "edge_text": edge_text })),
                created_at: chrono::Utc::now(),
            })],
        )
        .await
        .unwrap();

        vector_db
            .create_collection("EdgeType", "relationship_name", 3)
            .await
            .unwrap();
        vector_db
            .create_collection("Triplet", "text", 3)
            .await
            .unwrap();

        // Seed the point at the id cognify actually writes: hashed from the
        // retrieval text. Under the old code the delete looked for
        // `deterministic_id("worked_at")` and this point was never touched.
        let et_point = cognee_vector::VectorPoint::new(
            EdgeType::deterministic_id(edge_text),
            vec![1.0, 0.0, 0.0],
        );
        assert_ne!(
            EdgeType::deterministic_id(edge_text),
            EdgeType::deterministic_id(relationship_name),
            "the two derivations must differ, else this test proves nothing"
        );
        vector_db
            .index_points("EdgeType", "relationship_name", &[et_point])
            .await
            .unwrap();
        let triplet_point = cognee_vector::VectorPoint::new(triplet_id, vec![0.0, 1.0, 0.0]);
        vector_db
            .index_points("Triplet", "text", &[triplet_point])
            .await
            .unwrap();

        let result = svc
            .execute(&DeleteRequest {
                scope: DeleteScope::Dataset {
                    owner_id: owner,
                    dataset_name: "described_edge_ds".to_string(),
                    tenant_id: None,
                },
                mode: DeleteMode::Soft,
                memory_only: false,
            })
            .await
            .expect("execute should succeed");

        assert_eq!(result.deleted_datasets, 1);
        assert_eq!(result.deleted_vector_points, 2);
        assert_eq!(
            vector_db
                .collection_size("EdgeType", "relationship_name")
                .await
                .unwrap(),
            0,
            "the described edge's EdgeType vector should be removed"
        );
        assert_eq!(
            vector_db.collection_size("Triplet", "text").await.unwrap(),
            0,
            "the Triplet point must be removed"
        );
    }

    /// The delete-side proof of per-producer ownership rows: an entity a second
    /// data item claims survives the first one's deletion — graph node *and*
    /// vector point — and goes only when the last claimant does.
    #[tokio::test]
    async fn data_delete_keeps_an_entity_a_second_data_item_claims() {
        let (svc, storage, db, graph_db, vector_db) = make_service_with_graph_vector().await;
        let owner = Uuid::new_v4();

        let dataset = Dataset::new("two_owners_ds".to_string(), owner, None, Uuid::new_v4());
        let dataset_id = dataset.id;
        ops::datasets::create_dataset(&db, dataset).await.unwrap();

        let mut data_ids = Vec::new();
        for (name, content) in [
            ("one.txt", &b"content one"[..]),
            ("two.txt", &b"content two"[..]),
        ] {
            let location = storage.store(content, name).await.unwrap();
            let data_id = Uuid::new_v4();
            ops::data::create_data(
                &db,
                Data::builder(
                    data_id,
                    name,
                    location,
                    format!("file://{name}"),
                    "txt",
                    "text/plain",
                    format!("hash_{name}"),
                    owner,
                )
                .build(),
            )
            .await
            .unwrap();
            ops::datasets::attach_data_to_dataset(&db, dataset_id, data_id)
                .await
                .unwrap();
            data_ids.push(data_id);
        }

        // One merged entity, one ownership row per producing data item — the
        // shape `upsert_provenance` now writes.
        let entity_slug = Uuid::new_v4();
        for data_id in &data_ids {
            seed_provenance_nodes(
                &db,
                dataset_id,
                *data_id,
                owner,
                &[entity_slug],
                "Entity",
                serde_json::json!(["name"]),
            )
            .await;
        }

        graph_db
            .add_node_raw(serde_json::json!({"id": entity_slug.to_string(), "name": "Shared"}))
            .await
            .unwrap();
        vector_db
            .create_collection("Entity", "name", 3)
            .await
            .unwrap();
        vector_db
            .index_points(
                "Entity",
                "name",
                &[cognee_vector::VectorPoint::new(
                    entity_slug,
                    vec![1.0, 0.0, 0.0],
                )],
            )
            .await
            .unwrap();

        let delete_data = |data_id: Uuid| DeleteRequest {
            scope: DeleteScope::Data {
                owner_id: owner,
                data_id,
                dataset_name: Some("two_owners_ds".to_string()),
                delete_dataset_if_empty: false,
                tenant_id: None,
            },
            mode: DeleteMode::Soft,
            memory_only: false,
        };

        svc.execute(&delete_data(data_ids[0]))
            .await
            .expect("execute should succeed");

        assert_eq!(
            graph_db.node_count(),
            1,
            "the second data item still claims the entity"
        );
        assert_eq!(
            vector_db.collection_size("Entity", "name").await.unwrap(),
            1,
            "its vector point must survive too"
        );

        svc.execute(&delete_data(data_ids[1]))
            .await
            .expect("execute should succeed");

        assert_eq!(
            graph_db.node_count(),
            0,
            "the last claimant's deletion removes the entity"
        );
        assert_eq!(
            vector_db.collection_size("Entity", "name").await.unwrap(),
            0,
            "and its vector point"
        );
    }

    /// The delete-side proof of per-producer *edge* ownership rows: an edge a
    /// second data item claims survives the first one's deletion — both its
    /// `EdgeType` and its `Triplet` vector point — and goes only when the last
    /// claimant does.
    ///
    /// The two rows share a `slug` and differ in `data_id` and `id`, which is
    /// exactly the shape `upsert_provenance` writes. Rows are built here rather
    /// than through `seed_provenance_edges`, which randomizes the endpoints on
    /// every call.
    #[tokio::test]
    async fn data_delete_keeps_an_edge_a_second_data_item_claims() {
        let (svc, storage, db, _graph_db, vector_db) = make_service_with_graph_vector().await;
        let owner = Uuid::new_v4();

        let dataset = Dataset::new(
            "two_edge_owners_ds".to_string(),
            owner,
            None,
            Uuid::new_v4(),
        );
        let dataset_id = dataset.id;
        ops::datasets::create_dataset(&db, dataset).await.unwrap();

        let mut data_ids = Vec::new();
        for (name, content) in [
            ("one.txt", &b"content one"[..]),
            ("two.txt", &b"content two"[..]),
        ] {
            let location = storage.store(content, name).await.unwrap();
            let data_id = Uuid::new_v4();
            ops::data::create_data(
                &db,
                Data::builder(
                    data_id,
                    name,
                    location,
                    format!("file://{name}"),
                    "txt",
                    "text/plain",
                    format!("hash_{name}"),
                    owner,
                )
                .build(),
            )
            .await
            .unwrap();
            ops::datasets::attach_data_to_dataset(&db, dataset_id, data_id)
                .await
                .unwrap();
            data_ids.push(data_id);
        }

        let source_id = Uuid::new_v4();
        let target_id = Uuid::new_v4();
        let relationship_name = "knows";
        let edge_text = "Alice knows Bob";
        let triplet_id = Triplet::new(
            source_id,
            target_id,
            relationship_name.to_string(),
            String::new(),
        )
        .id;

        // One merged edge, one ownership row per producing data item.
        for data_id in &data_ids {
            ops::graph_storage::upsert_edges(
                &db,
                &[per_document_row(GraphEdge {
                    id: Uuid::new_v4(),
                    slug: triplet_id,
                    user_id: owner,
                    data_id: *data_id,
                    dataset_id,
                    pipeline_run_id: None,
                    source_node_id: source_id,
                    destination_node_id: target_id,
                    relationship_name: relationship_name.to_string(),
                    label: None,
                    attributes: Some(serde_json::json!({ "edge_text": edge_text })),
                    created_at: chrono::Utc::now(),
                })],
            )
            .await
            .unwrap();
        }

        vector_db
            .create_collection("EdgeType", "relationship_name", 3)
            .await
            .unwrap();
        vector_db
            .create_collection("Triplet", "text", 3)
            .await
            .unwrap();
        vector_db
            .index_points(
                "EdgeType",
                "relationship_name",
                &[cognee_vector::VectorPoint::new(
                    EdgeType::deterministic_id(edge_text),
                    vec![1.0, 0.0, 0.0],
                )],
            )
            .await
            .unwrap();
        vector_db
            .index_points(
                "Triplet",
                "text",
                &[cognee_vector::VectorPoint::new(
                    triplet_id,
                    vec![0.0, 1.0, 0.0],
                )],
            )
            .await
            .unwrap();

        let delete_data = |data_id: Uuid| DeleteRequest {
            scope: DeleteScope::Data {
                owner_id: owner,
                data_id,
                dataset_name: Some("two_edge_owners_ds".to_string()),
                delete_dataset_if_empty: false,
                tenant_id: None,
            },
            mode: DeleteMode::Soft,
            memory_only: false,
        };

        svc.execute(&delete_data(data_ids[0]))
            .await
            .expect("execute should succeed");

        assert_eq!(
            vector_db
                .collection_size("EdgeType", "relationship_name")
                .await
                .unwrap(),
            1,
            "the second data item still claims the edge"
        );
        assert_eq!(
            vector_db.collection_size("Triplet", "text").await.unwrap(),
            1,
            "its Triplet point must survive too"
        );

        svc.execute(&delete_data(data_ids[1]))
            .await
            .expect("execute should succeed");

        assert_eq!(
            vector_db
                .collection_size("EdgeType", "relationship_name")
                .await
                .unwrap(),
            0,
            "the last claimant's deletion removes the edge's EdgeType point"
        );
        assert_eq!(
            vector_db.collection_size("Triplet", "text").await.unwrap(),
            0,
            "and its Triplet point"
        );
    }

    /// A data-scoped delete finds the structural rows cognify records with a nil
    /// `data_id` through their source node, removes them with the item, and
    /// deletes an `EdgeType` point only when no surviving row claims its text:
    /// not a text another item's *different* edge shares, and not a row whose
    /// source entity another item still owns.
    #[tokio::test]
    async fn data_delete_removes_structural_rows_but_keeps_texts_survivors_claim() {
        let (svc, storage, db, _graph_db, vector_db) = make_service_with_graph_vector().await;
        let owner = Uuid::new_v4();

        let dataset = Dataset::new("structural_ds".to_string(), owner, None, Uuid::new_v4());
        let dataset_id = dataset.id;
        ops::datasets::create_dataset(&db, dataset).await.unwrap();

        let mut data_ids = Vec::new();
        for (name, content) in [("a.txt", &b"content a"[..]), ("b.txt", &b"content b"[..])] {
            let location = storage.store(content, name).await.unwrap();
            let data_id = Uuid::new_v4();
            ops::data::create_data(
                &db,
                Data::builder(
                    data_id,
                    name,
                    location,
                    format!("file://{name}"),
                    "txt",
                    "text/plain",
                    format!("hash_{name}"),
                    owner,
                )
                .build(),
            )
            .await
            .unwrap();
            ops::datasets::attach_data_to_dataset(&db, dataset_id, data_id)
                .await
                .unwrap();
            data_ids.push(data_id);
        }
        let (a, b) = (data_ids[0], data_ids[1]);

        let (chunk_a, chunk_b, doc_a, doc_b, entity, entity_type) = (
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
        );
        seed_provenance_nodes(
            &db,
            dataset_id,
            a,
            owner,
            &[chunk_a],
            "DocumentChunk",
            serde_json::json!([]),
        )
        .await;
        seed_provenance_nodes(
            &db,
            dataset_id,
            b,
            owner,
            &[chunk_b],
            "DocumentChunk",
            serde_json::json!([]),
        )
        .await;
        // The entity is merged from both items: one ownership row each.
        for data_id in [a, b] {
            seed_provenance_nodes(
                &db,
                dataset_id,
                data_id,
                owner,
                &[entity],
                "Entity",
                serde_json::json!([]),
            )
            .await;
        }

        let edge_row = |data_id: Uuid, source: Uuid, target: Uuid, name: &str, text: &str| {
            per_document_row(GraphEdge {
                id: Uuid::new_v4(),
                slug: Uuid::new_v4(),
                user_id: owner,
                data_id,
                dataset_id,
                pipeline_run_id: None,
                source_node_id: source,
                destination_node_id: target,
                relationship_name: name.to_string(),
                label: None,
                attributes: Some(serde_json::json!({ "edge_text": text })),
                created_at: chrono::Utc::now(),
            })
        };
        ops::graph_storage::upsert_edges(
            &db,
            &[
                // Structural rows: nil `data_id`, owner recoverable from the source.
                edge_row(
                    Uuid::nil(),
                    chunk_a,
                    doc_a,
                    "is_part_of",
                    "chunk a is part of a.",
                ),
                edge_row(
                    Uuid::nil(),
                    chunk_b,
                    doc_b,
                    "is_part_of",
                    "chunk b is part of b.",
                ),
                edge_row(
                    Uuid::nil(),
                    entity,
                    entity_type,
                    "is_a",
                    "alice is a person.",
                ),
                // Two different semantic edges with one retrieval text.
                edge_row(
                    a,
                    Uuid::new_v4(),
                    Uuid::new_v4(),
                    "knows",
                    "they know each other.",
                ),
                edge_row(
                    b,
                    Uuid::new_v4(),
                    Uuid::new_v4(),
                    "knows",
                    "they know each other.",
                ),
            ],
        )
        .await
        .unwrap();

        let texts = [
            "chunk a is part of a.",
            "chunk b is part of b.",
            "alice is a person.",
            "they know each other.",
        ];
        vector_db
            .create_collection("EdgeType", "relationship_name", 3)
            .await
            .unwrap();
        let points: Vec<_> = texts
            .iter()
            .map(|text| {
                cognee_vector::VectorPoint::new(
                    EdgeType::deterministic_id(text),
                    vec![1.0, 0.0, 0.0],
                )
            })
            .collect();
        vector_db
            .index_points("EdgeType", "relationship_name", &points)
            .await
            .unwrap();

        let delete_data = |data_id: Uuid| DeleteRequest {
            scope: DeleteScope::Data {
                owner_id: owner,
                data_id,
                dataset_name: Some("structural_ds".to_string()),
                delete_dataset_if_empty: false,
                tenant_id: None,
            },
            mode: DeleteMode::Soft,
            memory_only: false,
        };
        let has_point = |text: &str| {
            vector_db
                .get_payload(
                    "EdgeType",
                    "relationship_name",
                    EdgeType::deterministic_id(text),
                )
                .is_some()
        };

        svc.execute(&delete_data(a))
            .await
            .expect("execute should succeed");

        assert!(
            !has_point("chunk a is part of a."),
            "its own structural text goes"
        );
        assert!(
            has_point("chunk b is part of b."),
            "the other item's structural text stays"
        );
        assert!(
            has_point("alice is a person."),
            "the entity's row survives while the other item still owns the entity"
        );
        assert!(
            has_point("they know each other."),
            "a text another item's different edge claims stays"
        );
        let remaining = ops::graph_storage::get_edges_by_dataset(&db, dataset_id)
            .await
            .unwrap();
        assert_eq!(
            remaining.len(),
            3,
            "the item's structural row left the ledger with it"
        );
        assert!(remaining.iter().all(|row| row.source_node_id != chunk_a));

        svc.execute(&delete_data(b))
            .await
            .expect("execute should succeed");

        assert_eq!(
            vector_db
                .collection_size("EdgeType", "relationship_name")
                .await
                .unwrap(),
            0,
            "the last owner's deletion takes every point"
        );
        assert!(
            ops::graph_storage::get_edges_by_dataset(&db, dataset_id)
                .await
                .unwrap()
                .is_empty()
        );
    }

    /// Review follow-ups on the structural cleanup, through the service:
    ///
    /// * a structural row goes with the item when its *destination* is the
    ///   item's exclusive node, although its source is shared: the graph delete
    ///   detach-deletes that node, so the edge cannot survive it;
    /// * a structural row left behind by an earlier delete (both endpoints'
    ///   node rows gone) does not keep its text's point alive;
    /// * the provenance edge count is what was actually deleted.
    #[tokio::test]
    async fn data_delete_attributes_by_either_endpoint_and_ignores_orphans() {
        let (svc, storage, db, graph_db, vector_db) = make_service_with_graph_vector().await;
        let owner = Uuid::new_v4();
        let dataset = Dataset::new("either_ds".to_string(), owner, None, Uuid::new_v4());
        let dataset_id = dataset.id;
        ops::datasets::create_dataset(&db, dataset).await.unwrap();
        let mut data_ids = Vec::new();
        for name in ["a.txt", "b.txt"] {
            let location = storage.store(name.as_bytes(), name).await.unwrap();
            let data_id = Uuid::new_v4();
            ops::data::create_data(
                &db,
                Data::builder(
                    data_id,
                    name,
                    location,
                    format!("file://{name}"),
                    "txt",
                    "text/plain",
                    format!("hash_{name}"),
                    owner,
                )
                .build(),
            )
            .await
            .unwrap();
            ops::datasets::attach_data_to_dataset(&db, dataset_id, data_id)
                .await
                .unwrap();
            data_ids.push(data_id);
        }
        let (a, b) = (data_ids[0], data_ids[1]);

        // `alice` is merged from both items; `person` is exclusive to A and
        // `engineer` to B (a ledger whose type rows carry the producing item).
        let (alice, person, engineer, chunk_a, doc_a) = (
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
        );
        for data_id in [a, b] {
            seed_provenance_nodes(
                &db,
                dataset_id,
                data_id,
                owner,
                &[alice],
                "Entity",
                serde_json::json!([]),
            )
            .await;
        }
        seed_provenance_nodes(
            &db,
            dataset_id,
            a,
            owner,
            &[person, chunk_a, doc_a],
            "Entity",
            serde_json::json!([]),
        )
        .await;
        seed_provenance_nodes(
            &db,
            dataset_id,
            b,
            owner,
            &[engineer],
            "EntityType",
            serde_json::json!([]),
        )
        .await;
        for id in [alice, person, engineer, chunk_a, doc_a] {
            graph_db
                .add_node_raw(serde_json::json!({"id": id.to_string(), "type": "Entity"}))
                .await
                .unwrap();
        }
        graph_db
            .add_edge(&alice.to_string(), &person.to_string(), "is_a", None)
            .await
            .unwrap();
        graph_db
            .add_edge(&alice.to_string(), &engineer.to_string(), "is_a", None)
            .await
            .unwrap();

        let structural = |source: Uuid, target: Uuid, name: &str, text: Option<&str>| GraphEdge {
            id: Uuid::new_v4(),
            slug: Uuid::new_v4(),
            user_id: owner,
            data_id: Uuid::nil(),
            dataset_id,
            pipeline_run_id: None,
            source_node_id: source,
            destination_node_id: target,
            relationship_name: name.to_string(),
            label: None,
            attributes: text.map(|text| serde_json::json!({ "edge_text": text })),
            created_at: chrono::Utc::now(),
        };
        let orphan = structural(Uuid::new_v4(), Uuid::new_v4(), "is_part_of", None);
        ops::graph_storage::upsert_edges(
            &db,
            &[
                structural(alice, person, "is_a", Some("alice is a person.")),
                structural(alice, engineer, "is_a", Some("alice is a engineer.")),
                structural(chunk_a, doc_a, "is_part_of", None),
                // Left by an item deleted before this cleanup existed.
                orphan.clone(),
            ],
        )
        .await
        .unwrap();

        let texts = ["alice is a person.", "alice is a engineer.", "is_part_of"];
        vector_db
            .create_collection("EdgeType", "relationship_name", 3)
            .await
            .unwrap();
        let points: Vec<_> = texts
            .iter()
            .map(|text| {
                cognee_vector::VectorPoint::new(
                    EdgeType::deterministic_id(text),
                    vec![1.0, 0.0, 0.0],
                )
            })
            .collect();
        vector_db
            .index_points("EdgeType", "relationship_name", &points)
            .await
            .unwrap();
        let has_point = |text: &str| {
            vector_db
                .get_payload(
                    "EdgeType",
                    "relationship_name",
                    EdgeType::deterministic_id(text),
                )
                .is_some()
        };

        let result = svc
            .execute(&DeleteRequest {
                scope: DeleteScope::Data {
                    owner_id: owner,
                    data_id: a,
                    dataset_name: Some("either_ds".to_string()),
                    delete_dataset_if_empty: false,
                    tenant_id: None,
                },
                mode: DeleteMode::Soft,
                memory_only: false,
            })
            .await
            .expect("execute should succeed");

        assert!(
            graph_db.get_edges(&alice.to_string()).await.unwrap().len() == 1,
            "the graph delete took `alice -is_a-> person` with `person`"
        );
        assert!(
            !has_point("alice is a person."),
            "the edge whose destination A owned is gone, so is its point"
        );
        assert!(has_point("alice is a engineer."), "B's edge still needs it");
        assert!(
            !has_point("is_part_of"),
            "an orphaned row does not keep the shared point alive"
        );
        assert_eq!(
            result.deleted_provenance_edges, 2,
            "the two structural rows attributed to A, counted as deleted"
        );
        let mut remaining: Vec<Uuid> = ops::graph_storage::get_edges_by_dataset(&db, dataset_id)
            .await
            .unwrap()
            .into_iter()
            .map(|row| row.destination_node_id)
            .collect();
        remaining.sort();
        let mut expected = vec![engineer, orphan.destination_node_id];
        expected.sort();
        assert_eq!(
            remaining, expected,
            "B's row and the orphan (no item's row) remain"
        );
    }

    #[tokio::test]
    async fn delete_without_provenance_still_works() {
        let (svc, storage, db, graph_db, _vector_db) = make_service_with_graph_vector().await;
        let owner = Uuid::new_v4();
        seed_dataset_with_data(&db, &storage, owner, "no_prov_ds").await;

        // No provenance seeded -- graph/vector cleanup should be a no-op
        let result = svc
            .execute(&DeleteRequest {
                scope: DeleteScope::Dataset {
                    owner_id: owner,
                    dataset_name: "no_prov_ds".to_string(),
                    tenant_id: None,
                },
                mode: DeleteMode::Soft,
                memory_only: false,
            })
            .await
            .expect("execute should succeed");

        assert_eq!(result.deleted_datasets, 1);
        assert_eq!(result.deleted_graph_nodes, 0);
        assert_eq!(result.deleted_vector_points, 0);
        assert!(
            graph_db.is_empty().await.unwrap(),
            "graph should still be empty"
        );
    }

    #[tokio::test]
    async fn shared_node_not_removed_when_sibling_data_exists() {
        let (svc, storage, db, graph_db, _vector_db) = make_service_with_graph_vector().await;
        let owner = Uuid::new_v4();

        // Create dataset + first data item
        let dataset = Dataset::new("shared_ds".to_string(), owner, None, Uuid::new_v4());
        let dataset_id = dataset.id;
        ops::datasets::create_dataset(&db, dataset).await.unwrap();

        let loc1 = storage.store(b"content one", "one.txt").await.unwrap();
        let data_id_1 = Uuid::new_v4();
        let data1 = Data::builder(
            data_id_1,
            "one.txt",
            loc1,
            "file://one.txt",
            "txt",
            "text/plain",
            "hash_one",
            owner,
        )
        .build();
        ops::data::create_data(&db, data1).await.unwrap();
        ops::datasets::attach_data_to_dataset(&db, dataset_id, data_id_1)
            .await
            .unwrap();

        let loc2 = storage.store(b"content two", "two.txt").await.unwrap();
        let data_id_2 = Uuid::new_v4();
        let data2 = Data::builder(
            data_id_2,
            "two.txt",
            loc2,
            "file://two.txt",
            "txt",
            "text/plain",
            "hash_two",
            owner,
        )
        .build();
        ops::data::create_data(&db, data2).await.unwrap();
        ops::datasets::attach_data_to_dataset(&db, dataset_id, data_id_2)
            .await
            .unwrap();

        // Shared slug: both data items reference the same entity
        let shared_slug = Uuid::new_v4();
        let unique_slug = Uuid::new_v4();

        // data_id_1 has shared_slug + unique_slug
        seed_provenance_nodes(
            &db,
            dataset_id,
            data_id_1,
            owner,
            &[shared_slug, unique_slug],
            "Entity",
            serde_json::json!(["name"]),
        )
        .await;

        // data_id_2 also references shared_slug
        seed_provenance_nodes(
            &db,
            dataset_id,
            data_id_2,
            owner,
            &[shared_slug],
            "Entity",
            serde_json::json!(["name"]),
        )
        .await;

        // Add graph nodes
        graph_db
            .add_node_raw(serde_json::json!({"id": shared_slug.to_string(), "name": "Shared"}))
            .await
            .unwrap();
        graph_db
            .add_node_raw(serde_json::json!({"id": unique_slug.to_string(), "name": "Unique"}))
            .await
            .unwrap();
        assert_eq!(graph_db.node_count(), 2);

        // Delete data_id_1 from the dataset
        let result = svc
            .execute(&DeleteRequest {
                scope: DeleteScope::Data {
                    owner_id: owner,
                    data_id: data_id_1,
                    dataset_name: Some("shared_ds".to_string()),
                    delete_dataset_if_empty: false,
                    tenant_id: None,
                },
                mode: DeleteMode::Soft,
                memory_only: false,
            })
            .await
            .expect("execute should succeed");

        // unique_slug should be cleaned up; shared_slug should survive
        assert_eq!(
            result.deleted_graph_nodes, 1,
            "only the unique node should be deleted"
        );
        assert_eq!(
            graph_db.node_count(),
            1,
            "shared node should survive because data_id_2 also references it"
        );
    }

    // ------------------------------------------------------------------
    // New tests: relational DB provenance state verification
    // ------------------------------------------------------------------

    #[tokio::test]
    async fn test_data_deletion_cleans_relational_provenance() {
        let (svc, storage, db, _graph_db, _vector_db) = make_service_with_graph_vector().await;
        let owner = Uuid::new_v4();
        let (dataset_id, data_id) =
            seed_dataset_with_data(&db, &storage, owner, "prov_data_ds").await;

        // Seed provenance nodes and edges for this data item
        let node_slug = Uuid::new_v4();
        let edge_slug = Uuid::new_v4();
        seed_provenance_nodes(
            &db,
            dataset_id,
            data_id,
            owner,
            &[node_slug],
            "Entity",
            serde_json::json!(["name"]),
        )
        .await;
        seed_provenance_edges(&db, dataset_id, data_id, owner, &[edge_slug], "knows").await;

        // Verify provenance rows exist before deletion
        let nodes_before = ops::graph_storage::get_nodes_by_data(&db, data_id, dataset_id)
            .await
            .unwrap();
        let edges_before = ops::graph_storage::get_edges_by_data(&db, data_id, dataset_id)
            .await
            .unwrap();
        assert_eq!(
            nodes_before.len(),
            1,
            "should have 1 provenance node before delete"
        );
        assert_eq!(
            edges_before.len(),
            1,
            "should have 1 provenance edge before delete"
        );

        // Delete the data item
        let result = svc
            .execute(&DeleteRequest {
                scope: DeleteScope::Data {
                    owner_id: owner,
                    data_id,
                    dataset_name: Some("prov_data_ds".to_string()),
                    delete_dataset_if_empty: false,
                    tenant_id: None,
                },
                mode: DeleteMode::Soft,
                memory_only: false,
            })
            .await
            .expect("execute should succeed");

        assert_eq!(result.deleted_data, 1);
        assert_eq!(result.deleted_provenance_nodes, 1);
        assert_eq!(result.deleted_provenance_edges, 1);

        // Query DB directly: provenance rows should be gone
        let nodes_after = ops::graph_storage::get_nodes_by_data(&db, data_id, dataset_id)
            .await
            .unwrap();
        let edges_after = ops::graph_storage::get_edges_by_data(&db, data_id, dataset_id)
            .await
            .unwrap();
        assert!(
            nodes_after.is_empty(),
            "provenance nodes should be gone after data deletion"
        );
        assert!(
            edges_after.is_empty(),
            "provenance edges should be gone after data deletion"
        );
    }

    #[tokio::test]
    async fn test_dataset_deletion_cascades_relational_provenance() {
        let (svc, storage, db, _graph_db, _vector_db) = make_service_with_graph_vector().await;
        let owner = Uuid::new_v4();
        let (dataset_id, data_id) =
            seed_dataset_with_data(&db, &storage, owner, "prov_ds_ds").await;

        // Seed multiple provenance nodes and edges
        let node_slugs = [Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4()];
        let edge_slugs = [Uuid::new_v4(), Uuid::new_v4()];
        seed_provenance_nodes(
            &db,
            dataset_id,
            data_id,
            owner,
            &node_slugs,
            "Entity",
            serde_json::json!(["name"]),
        )
        .await;
        seed_provenance_edges(&db, dataset_id, data_id, owner, &edge_slugs, "related_to").await;

        // Verify provenance rows exist
        let nodes_before = ops::graph_storage::get_nodes_by_dataset(&db, dataset_id)
            .await
            .unwrap();
        let edges_before = ops::graph_storage::get_edges_by_dataset(&db, dataset_id)
            .await
            .unwrap();
        assert_eq!(nodes_before.len(), 3);
        assert_eq!(edges_before.len(), 2);

        // Delete the entire dataset
        let result = svc
            .execute(&DeleteRequest {
                scope: DeleteScope::Dataset {
                    owner_id: owner,
                    dataset_name: "prov_ds_ds".to_string(),
                    tenant_id: None,
                },
                mode: DeleteMode::Soft,
                memory_only: false,
            })
            .await
            .expect("execute should succeed");

        assert_eq!(result.deleted_datasets, 1);
        assert_eq!(result.deleted_data, 1);
        assert_eq!(result.deleted_provenance_nodes, 3);
        assert_eq!(result.deleted_provenance_edges, 2);

        // Query DB directly: all provenance rows for this dataset should be gone
        let nodes_after = ops::graph_storage::get_nodes_by_dataset(&db, dataset_id)
            .await
            .unwrap();
        let edges_after = ops::graph_storage::get_edges_by_dataset(&db, dataset_id)
            .await
            .unwrap();
        assert!(
            nodes_after.is_empty(),
            "provenance nodes should be gone after dataset deletion"
        );
        assert!(
            edges_after.is_empty(),
            "provenance edges should be gone after dataset deletion"
        );
    }

    #[tokio::test]
    async fn test_data_deletion_preserves_sibling_provenance() {
        let (svc, storage, db, _graph_db, _vector_db) = make_service_with_graph_vector().await;
        let owner = Uuid::new_v4();

        // Create one dataset with two data items
        let dataset = Dataset::new("sibling_ds".to_string(), owner, None, Uuid::new_v4());
        let dataset_id = dataset.id;
        ops::datasets::create_dataset(&db, dataset).await.unwrap();

        let loc1 = storage.store(b"content alpha", "alpha.txt").await.unwrap();
        let data_id_1 = Uuid::new_v4();
        let data1 = Data::builder(
            data_id_1,
            "alpha.txt",
            loc1,
            "file://alpha.txt",
            "txt",
            "text/plain",
            "hash_alpha",
            owner,
        )
        .build();
        ops::data::create_data(&db, data1).await.unwrap();
        ops::datasets::attach_data_to_dataset(&db, dataset_id, data_id_1)
            .await
            .unwrap();

        let loc2 = storage.store(b"content beta", "beta.txt").await.unwrap();
        let data_id_2 = Uuid::new_v4();
        let data2 = Data::builder(
            data_id_2,
            "beta.txt",
            loc2,
            "file://beta.txt",
            "txt",
            "text/plain",
            "hash_beta",
            owner,
        )
        .build();
        ops::data::create_data(&db, data2).await.unwrap();
        ops::datasets::attach_data_to_dataset(&db, dataset_id, data_id_2)
            .await
            .unwrap();

        // Seed separate provenance for each data item
        let slug_d1 = Uuid::new_v4();
        let edge_d1 = Uuid::new_v4();
        seed_provenance_nodes(
            &db,
            dataset_id,
            data_id_1,
            owner,
            &[slug_d1],
            "Entity",
            serde_json::json!(["name"]),
        )
        .await;
        seed_provenance_edges(&db, dataset_id, data_id_1, owner, &[edge_d1], "mentions").await;

        let slug_d2 = Uuid::new_v4();
        let edge_d2 = Uuid::new_v4();
        seed_provenance_nodes(
            &db,
            dataset_id,
            data_id_2,
            owner,
            &[slug_d2],
            "Entity",
            serde_json::json!(["name"]),
        )
        .await;
        seed_provenance_edges(&db, dataset_id, data_id_2, owner, &[edge_d2], "describes").await;

        // Verify 2 + 2 provenance rows total
        let all_nodes = ops::graph_storage::get_nodes_by_dataset(&db, dataset_id)
            .await
            .unwrap();
        let all_edges = ops::graph_storage::get_edges_by_dataset(&db, dataset_id)
            .await
            .unwrap();
        assert_eq!(all_nodes.len(), 2, "2 provenance nodes total before delete");
        assert_eq!(all_edges.len(), 2, "2 provenance edges total before delete");

        // Delete only data_id_1
        let result = svc
            .execute(&DeleteRequest {
                scope: DeleteScope::Data {
                    owner_id: owner,
                    data_id: data_id_1,
                    dataset_name: Some("sibling_ds".to_string()),
                    delete_dataset_if_empty: false,
                    tenant_id: None,
                },
                mode: DeleteMode::Soft,
                memory_only: false,
            })
            .await
            .expect("execute should succeed");

        assert_eq!(result.deleted_provenance_nodes, 1);
        assert_eq!(result.deleted_provenance_edges, 1);

        // data_id_1 provenance should be gone
        let d1_nodes = ops::graph_storage::get_nodes_by_data(&db, data_id_1, dataset_id)
            .await
            .unwrap();
        let d1_edges = ops::graph_storage::get_edges_by_data(&db, data_id_1, dataset_id)
            .await
            .unwrap();
        assert!(
            d1_nodes.is_empty(),
            "data_id_1 provenance nodes should be gone"
        );
        assert!(
            d1_edges.is_empty(),
            "data_id_1 provenance edges should be gone"
        );

        // data_id_2 provenance should survive
        let d2_nodes = ops::graph_storage::get_nodes_by_data(&db, data_id_2, dataset_id)
            .await
            .unwrap();
        let d2_edges = ops::graph_storage::get_edges_by_data(&db, data_id_2, dataset_id)
            .await
            .unwrap();
        assert_eq!(
            d2_nodes.len(),
            1,
            "data_id_2 provenance nodes should survive sibling deletion"
        );
        assert_eq!(
            d2_edges.len(),
            1,
            "data_id_2 provenance edges should survive sibling deletion"
        );
    }

    // ------------------------------------------------------------------
    // ACL authorization tests
    // ------------------------------------------------------------------

    /// Helper to create an AuthorizedDeleteService backed by a real SQLite DB.
    ///
    /// This crate has no `impl AclDb` backed by the database, so tests drive
    /// ACL decisions through `MockAclDb`; this helper grants all four permissions on
    /// every dataset by default so behavioural assertions keep passing.
    async fn make_authorized_service() -> (
        AuthorizedDeleteService,
        Arc<MockStorage>,
        Arc<cognee_database::DatabaseConnection>,
        Arc<cognee_test_utils::MockAclDb>,
    ) {
        use cognee_database::AclDb;

        let db = connect("sqlite::memory:").await.unwrap();
        initialize(&db).await.unwrap();
        let db = Arc::new(db);
        let storage = Arc::new(MockStorage::new());
        let acl = Arc::new(cognee_test_utils::MockAclDb::new());
        let svc = DeleteService::new(
            storage.clone() as Arc<dyn StorageTrait>,
            db.clone() as Arc<dyn DeleteDb>,
        );
        let auth_svc = AuthorizedDeleteService::new(
            svc,
            acl.clone() as Arc<dyn AclDb>,
            db.clone() as Arc<dyn DeleteDb>,
        );
        (auth_svc, storage, db, acl)
    }

    /// Grant the four canonical permissions on `dataset_id` to `principal_id`
    /// through the supplied `MockAclDb`, matching the production semantics
    /// of `ops::acl::grant_all_permissions_on_dataset` (which a database-backed
    /// `AclDb` would persist into a real `acls` table).
    async fn mock_grant_all_perms(
        acl: &Arc<cognee_test_utils::MockAclDb>,
        principal_id: Uuid,
        dataset_id: Uuid,
    ) {
        use cognee_database::AclDb;
        let acl_dyn: &dyn AclDb = acl.as_ref();
        acl_dyn
            .ensure_principal(principal_id, "user")
            .await
            .unwrap();
        for perm in ["read", "write", "delete", "share"] {
            acl_dyn
                .grant_permission(principal_id, dataset_id, perm)
                .await
                .unwrap();
        }
    }

    #[tokio::test]
    async fn authorized_delete_succeeds_with_permission() {
        let (svc, storage, db, acl) = make_authorized_service().await;
        let owner = Uuid::new_v4();
        let (dataset_id, _data_id) =
            seed_dataset_with_data(&db, &storage, owner, "acl_ok_ds").await;

        mock_grant_all_perms(&acl, owner, dataset_id).await;

        let result = svc
            .execute(
                &DeleteRequest {
                    scope: DeleteScope::Dataset {
                        owner_id: owner,
                        dataset_name: "acl_ok_ds".to_string(),
                        tenant_id: None,
                    },
                    mode: DeleteMode::Soft,
                    memory_only: false,
                },
                owner,
                None,
            )
            .await
            .expect("authorized delete should succeed");

        assert_eq!(result.deleted_datasets, 1);
        assert_eq!(result.deleted_data, 1);
    }

    /// SDK-936. Scenario: Bob holds only a `delete` grant on Alice's
    /// dataset. Expected (Python authorizes delete by grant on the dataset
    /// id, `datasets.py:184-313` at f154b32): the by-id scopes let Bob delete
    /// a data item and then the dataset; a principal without the grant is
    /// `PermissionDenied` before anything is touched.
    #[tokio::test]
    async fn authorized_by_id_scopes_honour_a_non_owner_delete_grant() {
        use cognee_database::AclDb;
        let (svc, storage, db, acl) = make_authorized_service().await;
        let alice = Uuid::new_v4();
        let bob = Uuid::new_v4();
        let mallory = Uuid::new_v4();
        let (dataset_id, data_id) =
            seed_dataset_with_data(&db, &storage, alice, "shared_delete").await;
        let acl_dyn: &dyn AclDb = acl.as_ref();
        acl_dyn
            .grant_permission(bob, dataset_id, "delete")
            .await
            .unwrap();

        let by_id = |scope| DeleteRequest {
            scope,
            mode: DeleteMode::Soft,
            memory_only: false,
        };
        let err = svc
            .execute(
                &by_id(DeleteScope::DatasetById { dataset_id }),
                mallory,
                None,
            )
            .await
            .expect_err("no grant, no delete");
        assert!(matches!(err, DeleteError::PermissionDenied(_)), "{err:?}");

        let result = svc
            .execute(
                &by_id(DeleteScope::DataInDataset {
                    dataset_id,
                    data_id,
                    delete_dataset_if_empty: false,
                }),
                bob,
                None,
            )
            .await
            .expect("a delete grant must let a non-owner delete a data item");
        assert_eq!(result.deleted_dataset_links, 1);

        let result = svc
            .execute(&by_id(DeleteScope::DatasetById { dataset_id }), bob, None)
            .await
            .expect("a delete grant must let a non-owner delete the dataset");
        assert_eq!(result.deleted_datasets, 1);
    }

    /// `DataInDataset` refuses an item that exists but is not in the dataset:
    /// the shared stores would otherwise clean it up in every dataset it
    /// belongs to.
    #[tokio::test]
    async fn data_in_dataset_refuses_an_item_of_another_dataset() {
        let (svc, storage, db, acl) = make_authorized_service().await;
        let owner = Uuid::new_v4();
        let (dataset_a, _) = seed_dataset_with_data(&db, &storage, owner, "a_ds").await;
        let (_, data_b) = seed_dataset_with_data(&db, &storage, owner, "b_ds").await;
        mock_grant_all_perms(&acl, owner, dataset_a).await;

        let err = svc
            .execute(
                &DeleteRequest {
                    scope: DeleteScope::DataInDataset {
                        dataset_id: dataset_a,
                        data_id: data_b,
                        delete_dataset_if_empty: false,
                    },
                    mode: DeleteMode::Soft,
                    memory_only: false,
                },
                owner,
                None,
            )
            .await
            .expect_err("an item outside the dataset must be refused");
        assert!(matches!(err, DeleteError::Validation(_)), "{err:?}");
    }

    /// SDK-1039 P21. A pre-fork id (the `legacy_id` of a forked row) resolves
    /// in the dataset: the delete acts on the forked row and its receipt
    /// reports the resolved id, as Python's does. From another dataset the
    /// legacy id resolves to nothing and no row is touched.
    #[tokio::test]
    async fn data_in_dataset_resolves_a_legacy_id_and_reports_the_resolved_id() {
        let (svc, storage, db, acl) = make_authorized_service().await;
        let owner = Uuid::new_v4();
        let (dataset_id, data_id) = seed_dataset_with_data(&db, &storage, owner, "fork_ds").await;
        let (other_dataset, _) = seed_dataset_with_data(&db, &storage, owner, "other_ds").await;
        mock_grant_all_perms(&acl, owner, dataset_id).await;
        mock_grant_all_perms(&acl, owner, other_dataset).await;

        let legacy = Uuid::new_v4();
        let mut row = ops::data::get_data(&db, data_id).await.unwrap().unwrap();
        row.legacy_id = Some(legacy);
        ops::data::update_data(&db, row).await.unwrap();

        let request = |dataset_id| DeleteRequest {
            scope: DeleteScope::DataInDataset {
                dataset_id,
                data_id: legacy,
                delete_dataset_if_empty: false,
            },
            mode: DeleteMode::Soft,
            memory_only: false,
        };

        // In the other dataset the legacy id is unknown: the missing-row path
        // runs and nothing is detached.
        let result = svc
            .execute(&request(other_dataset), owner, None)
            .await
            .expect("an unknown id is the missing-row path");
        assert_eq!(result.deleted_dataset_links, 0);
        assert!(
            ops::data::get_data(&db, data_id).await.unwrap().is_some(),
            "the forked row is untouched"
        );

        let result = svc
            .execute(&request(dataset_id), owner, None)
            .await
            .expect("the legacy id resolves in the fork's dataset");
        assert_eq!(result.deleted_dataset_links, 1);
        assert_eq!(result.deleted_data, 1);
        assert_eq!(
            result.data_id,
            Some(data_id),
            "the receipt names the resolved id"
        );
    }

    #[tokio::test]
    async fn authorized_delete_fails_without_permission() {
        use cognee_database::AclDb;
        let (svc, storage, db, acl) = make_authorized_service().await;
        let owner = Uuid::new_v4();
        seed_dataset_with_data(&db, &storage, owner, "acl_fail_ds").await;

        // Do NOT grant any permissions.
        // Ensure the principal exists but without delete permission.
        let acl_dyn: &dyn AclDb = acl.as_ref();
        acl_dyn.ensure_principal(owner, "user").await.unwrap();

        let err = svc
            .execute(
                &DeleteRequest {
                    scope: DeleteScope::Dataset {
                        owner_id: owner,
                        dataset_name: "acl_fail_ds".to_string(),
                        tenant_id: None,
                    },
                    mode: DeleteMode::Soft,
                    memory_only: false,
                },
                owner,
                None,
            )
            .await
            .expect_err("should fail without delete permission");

        assert!(
            matches!(err, DeleteError::PermissionDenied(_)),
            "expected PermissionDenied, got: {err:?}"
        );
    }

    #[tokio::test]
    async fn authorized_delete_with_wrong_principal_fails() {
        use cognee_database::AclDb;
        let (svc, storage, db, acl) = make_authorized_service().await;
        let owner_a = Uuid::new_v4();
        let owner_b = Uuid::new_v4();
        let (dataset_id, _data_id) =
            seed_dataset_with_data(&db, &storage, owner_a, "acl_wrong_principal").await;

        // Grant permissions to owner_a only
        mock_grant_all_perms(&acl, owner_a, dataset_id).await;
        // Ensure owner_b exists as principal but has no permissions
        let acl_dyn: &dyn AclDb = acl.as_ref();
        acl_dyn.ensure_principal(owner_b, "user").await.unwrap();

        let err = svc
            .execute(
                &DeleteRequest {
                    scope: DeleteScope::Dataset {
                        owner_id: owner_a,
                        dataset_name: "acl_wrong_principal".to_string(),
                        tenant_id: None,
                    },
                    mode: DeleteMode::Soft,
                    memory_only: false,
                },
                owner_b, // wrong principal
                None,
            )
            .await
            .expect_err("should fail for wrong principal");

        assert!(
            matches!(err, DeleteError::PermissionDenied(_)),
            "expected PermissionDenied for wrong principal, got: {err:?}"
        );
    }

    #[tokio::test]
    async fn authorized_delete_after_permission_grant() {
        use cognee_database::AclDb;
        let (svc, storage, db, acl) = make_authorized_service().await;
        let owner_a = Uuid::new_v4();
        let user_b = Uuid::new_v4();
        let (dataset_id, _data_id) =
            seed_dataset_with_data(&db, &storage, owner_a, "acl_delegated").await;

        // Owner A gets all permissions
        mock_grant_all_perms(&acl, owner_a, dataset_id).await;

        // Grant "delete" to user B (delegated access)
        let acl_dyn: &dyn AclDb = acl.as_ref();
        acl_dyn.ensure_principal(user_b, "user").await.unwrap();
        acl_dyn
            .grant_permission(user_b, dataset_id, "delete")
            .await
            .unwrap();

        // User B should now be able to delete
        let result = svc
            .execute(
                &DeleteRequest {
                    // Grant reach goes only through ids: a by-name scope
                    // must name the caller's own dataset.
                    scope: DeleteScope::DatasetById { dataset_id },
                    mode: DeleteMode::Soft,
                    memory_only: false,
                },
                user_b,
                None,
            )
            .await
            .expect("delegated delete should succeed");

        assert_eq!(result.deleted_datasets, 1);
    }

    #[tokio::test]
    async fn delete_cascades_acl_entries() {
        // This test used to verify FK CASCADE on `acls.dataset_id` through
        // the real `ops::acl::*` standalone functions. With the `acls` table
        // no longer part of the OSS schema, OSS cannot exercise the
        // production CASCADE. To keep the OSS test
        // surface meaningful we drive the in-memory `MockAclDb` and verify
        // the grant + delete-dataset interaction at the trait level: the
        // grant exists before and is unaffected by deleting the OSS
        // `datasets` row (the mock has no FK cascade).
        use cognee_database::AclDb;
        let db = connect("sqlite::memory:").await.unwrap();
        initialize(&db).await.unwrap();
        let owner = Uuid::new_v4();
        let storage = MockStorage::new();
        let acl = Arc::new(cognee_test_utils::MockAclDb::new());

        let (dataset_id, _data_id) =
            seed_dataset_with_data(&db, &storage, owner, "cascade_ds").await;
        mock_grant_all_perms(&acl, owner, dataset_id).await;

        // Verify ACLs exist via the mock.
        let acl_dyn: &dyn AclDb = acl.as_ref();
        let has_delete = acl_dyn
            .has_permission(owner, dataset_id, "delete")
            .await
            .unwrap();
        assert!(has_delete, "should have delete permission before cascade");

        // Delete the dataset directly (bypasses DeleteService).
        ops::datasets::delete_dataset(&db, dataset_id)
            .await
            .unwrap();

        // The mock has no FK cascade — the grant is still present.
        let has_delete_after = acl_dyn
            .has_permission(owner, dataset_id, "delete")
            .await
            .unwrap();
        assert!(
            has_delete_after,
            "MockAclDb does not cascade, so the grant must survive the dataset delete"
        );
    }

    // ------------------------------------------------------------------
    // Role / tenant inheritance (issue #206)
    //
    // Python `check_permission_on_dataset` → `get_specific_user_permission_
    // datasets` → `get_all_user_permission_datasets` resolves direct, tenant
    // and role grants for every permission type. The delete path must use
    // the roles-aware methods (`has_permission_in_tenant`,
    // `authorized_dataset_ids_in_tenant`) so a principal holding `delete` only through
    // a role or tenant is admitted. Each test below grants to a role/tenant
    // id and calls as the member user; with the plain variants the grant is
    // invisible and every one of these goes red.
    // ------------------------------------------------------------------

    /// Scenario: `delete` granted to a *role*; the caller holds the role.
    /// Exercises `require_delete_permission` (by-id scope →
    /// `has_permission_in_tenant`).
    #[tokio::test]
    async fn authorized_delete_via_role_grant_dataset_scope() {
        use cognee_database::AclDb;
        let (svc, storage, db, acl) = make_authorized_service().await;
        let owner = Uuid::new_v4();
        let member = Uuid::new_v4();
        let role = Uuid::new_v4();
        let (dataset_id, _data_id) =
            seed_dataset_with_data(&db, &storage, owner, "acl_role_ds").await;

        // A role only confers grants within a tenant the user belongs to
        // (AclDb's contract, and Python nests the role walk in the tenant loop).
        acl.add_user_to_tenant(member, Uuid::new_v4());
        acl.add_user_to_role(member, role);
        let acl_dyn: &dyn AclDb = acl.as_ref();
        acl_dyn
            .grant_permission(role, dataset_id, "delete")
            .await
            .unwrap();
        // Sanity: the member has no direct grant of its own.
        assert!(!acl.has_grant(member, dataset_id, "delete"));

        let result = svc
            .execute(
                &DeleteRequest {
                    // Grant reach goes only through ids: a by-name scope
                    // must name the caller's own dataset.
                    scope: DeleteScope::DatasetById { dataset_id },
                    mode: DeleteMode::Soft,
                    memory_only: false,
                },
                member,
                None,
            )
            .await
            .expect("a role-held delete grant must authorize the delete");
        assert_eq!(result.deleted_datasets, 1);
    }

    /// Scenario: a role grants `read` but not `delete`.
    /// Expected: still denied — inheritance must not widen the permission.
    #[tokio::test]
    async fn authorized_delete_via_role_with_wrong_permission_is_denied() {
        use cognee_database::AclDb;
        let (svc, storage, db, acl) = make_authorized_service().await;
        let owner = Uuid::new_v4();
        let member = Uuid::new_v4();
        let role = Uuid::new_v4();
        let (dataset_id, _data_id) =
            seed_dataset_with_data(&db, &storage, owner, "acl_role_read_only").await;

        // A role only confers grants within a tenant the user belongs to
        // (AclDb's contract, and Python nests the role walk in the tenant loop).
        acl.add_user_to_tenant(member, Uuid::new_v4());
        acl.add_user_to_role(member, role);
        let acl_dyn: &dyn AclDb = acl.as_ref();
        acl_dyn
            .grant_permission(role, dataset_id, "read")
            .await
            .unwrap();

        let err = svc
            .execute(
                &DeleteRequest {
                    scope: DeleteScope::Dataset {
                        owner_id: owner,
                        dataset_name: "acl_role_read_only".to_string(),
                        tenant_id: None,
                    },
                    mode: DeleteMode::Soft,
                    memory_only: false,
                },
                member,
                None,
            )
            .await
            .expect_err("a role-held read grant must not authorize delete");
        assert!(
            matches!(err, DeleteError::PermissionDenied(_)),
            "expected PermissionDenied, got: {err:?}"
        );
    }

    /// Scenario: User scope; the owner has two datasets, one granted to the
    /// caller directly and one granted only to a *tenant* the caller belongs
    /// to. Exercises the `authorized_dataset_ids_in_tenant` set-cover in the
    /// `DeleteScope::User` branch. A third, ungranted dataset must still deny.
    #[tokio::test]
    async fn authorized_delete_via_tenant_grant_user_scope() {
        use cognee_database::AclDb;
        let (svc, storage, db, acl) = make_authorized_service().await;
        let owner = Uuid::new_v4();
        let member = Uuid::new_v4();
        let tenant = Uuid::new_v4();
        let (direct_ds, _) = seed_dataset_with_data(&db, &storage, owner, "user_direct").await;
        let (tenant_ds, _) = seed_dataset_with_data(&db, &storage, owner, "user_tenant").await;

        acl.add_user_to_tenant(member, tenant);
        let acl_dyn: &dyn AclDb = acl.as_ref();
        acl_dyn
            .grant_permission(member, direct_ds, "delete")
            .await
            .unwrap();
        acl_dyn
            .grant_permission(tenant, tenant_ds, "delete")
            .await
            .unwrap();

        let request = DeleteRequest {
            scope: DeleteScope::User {
                owner_id: owner,
                tenant_id: None,
            },
            mode: DeleteMode::Soft,
            memory_only: false,
        };
        let result = svc
            .execute(&request, member, None)
            .await
            .expect("direct + tenant grants must cover every owner dataset");
        assert_eq!(result.deleted_datasets, 2);

        // Now an ungranted dataset appears for the same owner: the cover
        // check must fail even though the member still holds the others.
        seed_dataset_with_data(&db, &storage, owner, "user_ungranted").await;
        let err = svc
            .execute(&request, member, None)
            .await
            .expect_err("an owner dataset with no grant must deny User scope");
        assert!(
            matches!(err, DeleteError::PermissionDenied(_)),
            "expected PermissionDenied, got: {err:?}"
        );
    }

    /// Scenario: All scope; every dataset in the DB is granted to a *role*
    /// the caller holds. Exercises `authorized_dataset_ids_in_tenant` in the
    /// `DeleteScope::All` branch.
    #[tokio::test]
    async fn authorized_delete_via_role_grant_all_scope() {
        use cognee_database::AclDb;
        let (svc, storage, db, acl) = make_authorized_service().await;
        let owner_a = Uuid::new_v4();
        let owner_b = Uuid::new_v4();
        let admin = Uuid::new_v4();
        let admin_role = Uuid::new_v4();
        let (ds_a, _) = seed_dataset_with_data(&db, &storage, owner_a, "all_a").await;
        let (ds_b, _) = seed_dataset_with_data(&db, &storage, owner_b, "all_b").await;

        // A role only confers grants within a tenant the user belongs to
        // (AclDb's contract, and Python nests the role walk in the tenant loop).
        acl.add_user_to_tenant(admin, Uuid::new_v4());
        acl.add_user_to_role(admin, admin_role);
        let acl_dyn: &dyn AclDb = acl.as_ref();
        for ds in [ds_a, ds_b] {
            acl_dyn
                .grant_permission(admin_role, ds, "delete")
                .await
                .unwrap();
        }
        assert_eq!(
            acl_dyn
                .authorized_dataset_ids(admin, "delete")
                .await
                .unwrap()
                .len(),
            0,
            "sanity: the admin holds nothing directly"
        );

        let result = svc
            .execute(
                &DeleteRequest {
                    scope: DeleteScope::All,
                    mode: DeleteMode::Soft,
                    memory_only: false,
                },
                admin,
                None,
            )
            .await
            .expect("role-held delete on every dataset must authorize All scope");
        assert_eq!(result.deleted_datasets, 2);
    }

    #[tokio::test]
    async fn unauthorized_service_still_works() {
        // The plain DeleteService (without ACL wrapper) should continue
        // to work based on owner_id matching only.
        let (svc, storage, db) = make_service().await;
        let owner = Uuid::new_v4();
        seed_dataset_with_data(&db, &storage, owner, "no_acl_ds").await;

        // No ACL grants needed — plain service doesn't check them
        let result = svc
            .execute(&DeleteRequest {
                scope: DeleteScope::Dataset {
                    owner_id: owner,
                    dataset_name: "no_acl_ds".to_string(),
                    tenant_id: None,
                },
                mode: DeleteMode::Soft,
                memory_only: false,
            })
            .await
            .expect("plain service should succeed without ACL");

        assert_eq!(result.deleted_datasets, 1);
        assert_eq!(result.deleted_data, 1);
    }

    #[tokio::test]
    async fn authorized_preview_checks_acl() {
        use cognee_database::AclDb;
        let (svc, storage, db, acl) = make_authorized_service().await;
        let owner = Uuid::new_v4();
        seed_dataset_with_data(&db, &storage, owner, "preview_acl_ds").await;

        // Without permission, even preview should fail
        let acl_dyn: &dyn AclDb = acl.as_ref();
        acl_dyn.ensure_principal(owner, "user").await.unwrap();

        let err = svc
            .preview(
                &DeleteRequest {
                    scope: DeleteScope::Dataset {
                        owner_id: owner,
                        dataset_name: "preview_acl_ds".to_string(),
                        tenant_id: None,
                    },
                    mode: DeleteMode::Soft,
                    memory_only: false,
                },
                owner,
                None,
            )
            .await
            .expect_err("preview should fail without permission");

        assert!(
            matches!(err, DeleteError::PermissionDenied(_)),
            "expected PermissionDenied on preview, got: {err:?}"
        );
    }

    // ------------------------------------------------------------------
    // Hard delete mode tests
    // ------------------------------------------------------------------

    #[tokio::test]
    async fn hard_delete_removes_degree_one_entities() {
        let (svc, storage, db, graph_db, _vector_db) = make_service_with_graph_vector().await;
        let owner = Uuid::new_v4();
        let (dataset_id, _data_id) =
            seed_dataset_with_data(&db, &storage, owner, "hard_del_ds").await;

        // Add an Entity node with degree 1 (one edge to a type node)
        graph_db
            .add_node_raw(serde_json::json!({
                "id": "entity-orphan",
                "type": "Entity",
                "name": "OrphanEntity"
            }))
            .await
            .unwrap();
        graph_db
            .add_node_raw(serde_json::json!({
                "id": "type-node",
                "type": "EntityType",
                "name": "Person"
            }))
            .await
            .unwrap();
        // Single edge: entity-orphan -> type-node
        // entity-orphan has degree 1, type-node has degree 1
        graph_db
            .add_edge("entity-orphan", "type-node", "is_a", None)
            .await
            .unwrap();

        assert_eq!(graph_db.node_count(), 2);

        // Seed provenance so cleanup_dataset has something to work with
        let entity_slug = Uuid::new_v4();
        seed_provenance_nodes(
            &db,
            dataset_id,
            _data_id,
            owner,
            &[entity_slug],
            "Entity",
            serde_json::json!(["name"]),
        )
        .await;

        let result = svc
            .execute(&DeleteRequest {
                scope: DeleteScope::Dataset {
                    owner_id: owner,
                    dataset_name: "hard_del_ds".to_string(),
                    tenant_id: None,
                },
                mode: DeleteMode::Hard,
                memory_only: false,
            })
            .await
            .expect("hard delete should succeed");

        assert_eq!(result.deleted_datasets, 1);
        // After dataset cleanup removes tracked nodes, the orphan sweep finds
        // degree-one nodes. Since both nodes started with degree 1, both should
        // be swept (after normal cleanup may have already removed tracked ones,
        // the sweep catches any remaining degree-one nodes).
        // The exact counts depend on whether cleanup_dataset already removed
        // entity-orphan via provenance. The important thing is that the graph
        // ends up clean.
        let remaining_nodes = graph_db.node_count();
        assert_eq!(
            remaining_nodes, 0,
            "all orphan nodes should be removed after hard delete"
        );
    }

    #[tokio::test]
    async fn soft_delete_does_not_sweep_orphans() {
        let (svc, storage, db, graph_db, _vector_db) = make_service_with_graph_vector().await;
        let owner = Uuid::new_v4();
        seed_dataset_with_data(&db, &storage, owner, "soft_del_ds").await;

        // Add orphan entity (degree 1)
        graph_db
            .add_node_raw(serde_json::json!({
                "id": "orphan-soft",
                "type": "Entity",
                "name": "SoftOrphan"
            }))
            .await
            .unwrap();
        graph_db
            .add_node_raw(serde_json::json!({
                "id": "type-soft",
                "type": "EntityType",
                "name": "Thing"
            }))
            .await
            .unwrap();
        graph_db
            .add_edge("orphan-soft", "type-soft", "is_a", None)
            .await
            .unwrap();

        let result = svc
            .execute(&DeleteRequest {
                scope: DeleteScope::Dataset {
                    owner_id: owner,
                    dataset_name: "soft_del_ds".to_string(),
                    tenant_id: None,
                },
                mode: DeleteMode::Soft,
                memory_only: false,
            })
            .await
            .expect("soft delete should succeed");

        // Soft delete should NOT sweep orphans
        assert_eq!(result.deleted_orphan_entities, 0);
        assert_eq!(result.deleted_orphan_entity_types, 0);
        // Orphan nodes should still exist
        assert_eq!(
            graph_db.node_count(),
            2,
            "orphan nodes should survive soft delete"
        );
    }

    #[tokio::test]
    async fn hard_delete_preserves_well_connected_entities() {
        let (svc, storage, db, graph_db, _vector_db) = make_service_with_graph_vector().await;
        let owner = Uuid::new_v4();
        seed_dataset_with_data(&db, &storage, owner, "hard_preserve_ds").await;

        // Add a well-connected Entity (degree 3)
        graph_db
            .add_node_raw(serde_json::json!({
                "id": "connected-entity",
                "type": "Entity",
                "name": "WellConnected"
            }))
            .await
            .unwrap();
        graph_db
            .add_node_raw(serde_json::json!({
                "id": "neighbor-1",
                "type": "DocumentChunk",
                "text": "chunk1"
            }))
            .await
            .unwrap();
        graph_db
            .add_node_raw(serde_json::json!({
                "id": "neighbor-2",
                "type": "DocumentChunk",
                "text": "chunk2"
            }))
            .await
            .unwrap();
        graph_db
            .add_node_raw(serde_json::json!({
                "id": "type-node",
                "type": "EntityType",
                "name": "Person"
            }))
            .await
            .unwrap();

        // connected-entity has 3 edges -> degree 3
        graph_db
            .add_edge("neighbor-1", "connected-entity", "contains", None)
            .await
            .unwrap();
        graph_db
            .add_edge("neighbor-2", "connected-entity", "contains", None)
            .await
            .unwrap();
        graph_db
            .add_edge("connected-entity", "type-node", "is_a", None)
            .await
            .unwrap();

        let result = svc
            .execute(&DeleteRequest {
                scope: DeleteScope::Dataset {
                    owner_id: owner,
                    dataset_name: "hard_preserve_ds".to_string(),
                    tenant_id: None,
                },
                mode: DeleteMode::Hard,
                memory_only: false,
            })
            .await
            .expect("hard delete should succeed");

        // The well-connected entity (degree 3) should survive
        assert!(
            graph_db.has_node("connected-entity").await.unwrap(),
            "well-connected entity should survive hard delete"
        );
        // No orphan entities should have been swept
        assert_eq!(result.deleted_orphan_entities, 0);
    }

    // ------------------------------------------------------------------
    // Pipeline runs / pipeline_status cleanup tests
    // ------------------------------------------------------------------

    #[tokio::test]
    async fn test_dataset_deletion_clears_pipeline_status() {
        let (svc, storage, db) = make_service().await;
        let owner = Uuid::new_v4();
        let (dataset_id, data_id) =
            seed_dataset_with_data(&db, &storage, owner, "ps_clear_ds").await;

        // Set pipeline_status JSON on the data record with an entry for this dataset
        let dataset_id_hex = cognee_database::uuid_hex::to_hex(dataset_id);
        let status_json = serde_json::json!({
            "cognify_pipeline": {
                dataset_id_hex: "DATA_ITEM_PROCESSING_COMPLETED"
            }
        });
        let data = ops::data::get_data(&db, data_id).await.unwrap().unwrap();
        let updated_data = Data {
            pipeline_status: Some(status_json.to_string()),
            ..data
        };
        ops::data::update_data(&db, updated_data).await.unwrap();

        // Verify pipeline_status is set
        let data_before = ops::data::get_data(&db, data_id).await.unwrap().unwrap();
        assert!(
            data_before.pipeline_status.is_some(),
            "pipeline_status should be set before deletion"
        );

        // Delete the dataset
        let result = svc
            .execute(&DeleteRequest {
                scope: DeleteScope::Dataset {
                    owner_id: owner,
                    dataset_name: "ps_clear_ds".to_string(),
                    tenant_id: None,
                },
                mode: DeleteMode::Soft,
                memory_only: false,
            })
            .await
            .expect("execute should succeed");

        assert_eq!(result.deleted_datasets, 1);
        assert_eq!(result.cleared_pipeline_statuses, 1);

        // Data record should still exist (was deleted because only link was
        // to the deleted dataset). Let us verify by creating a scenario where
        // the data survives deletion.
    }

    /// Deleting a dataset clears the status of its own rows only. A row of
    /// another dataset whose `pipeline_status` names both datasets (as a row
    /// forked by the dataset-scoping migration does) is not touched, as in
    /// Python, where `delete_dataset` reaches only `Data.dataset_id` rows.
    #[tokio::test]
    async fn test_dataset_deletion_clears_pipeline_status_data_survives() {
        let (svc, storage, db) = make_service().await;
        let owner = Uuid::new_v4();
        let ([ds1_id, ds2_id], [_, row2], _) =
            seed_same_content_in_two_datasets(&db, &storage, owner, ["ps_ds1", "ps_ds2"]).await;

        // Both rows carry status entries for both datasets.
        let ds1_hex = cognee_database::uuid_hex::to_hex(ds1_id);
        let ds2_hex = cognee_database::uuid_hex::to_hex(ds2_id);
        let status_json = serde_json::json!({
            "cognify_pipeline": {
                ds1_hex.clone(): "DATA_ITEM_PROCESSING_COMPLETED",
                ds2_hex.clone(): "DATA_ITEM_PROCESSING_COMPLETED"
            }
        });
        for dataset_id in [ds1_id, ds2_id] {
            for row in ops::datasets::get_dataset_data(&db, dataset_id)
                .await
                .unwrap()
            {
                let updated_data = Data {
                    pipeline_status: Some(status_json.to_string()),
                    ..row
                };
                ops::data::update_data(&db, updated_data).await.unwrap();
            }
        }

        // Delete dataset 1 only
        let result = svc
            .execute(&DeleteRequest {
                scope: DeleteScope::Dataset {
                    owner_id: owner,
                    dataset_name: "ps_ds1".to_string(),
                    tenant_id: None,
                },
                mode: DeleteMode::Soft,
                memory_only: false,
            })
            .await
            .expect("execute should succeed");

        assert_eq!(result.deleted_datasets, 1);
        assert_eq!(result.deleted_data, 1, "ps_ds1's own row is deleted");
        assert_eq!(result.cleared_pipeline_statuses, 1);

        // ps_ds2's row survives with its status as it was.
        let data_after = ops::data::get_data(&db, row2).await.unwrap().unwrap();
        let status_after: serde_json::Value =
            serde_json::from_str(data_after.pipeline_status.as_deref().unwrap_or("{}")).unwrap();
        assert_eq!(
            status_after, status_json,
            "another dataset's row is untouched"
        );
    }

    #[tokio::test]
    async fn test_data_deletion_removes_the_datasets_pipeline_runs() {
        let (svc, storage, db) = make_service().await;
        let owner = Uuid::new_v4();
        let (dataset_id, data_id) =
            seed_dataset_with_data(&db, &storage, owner, "pr_invalidate_ds").await;

        // Insert a pipeline_runs row for this dataset
        let pipeline_run = cognee_database::PipelineRun {
            id: Uuid::new_v4(),
            created_at: chrono::Utc::now(),
            status: cognee_database::PipelineRunStatus::Completed,
            pipeline_run_id: Uuid::new_v4(),
            pipeline_name: "cognify_pipeline".to_string(),
            pipeline_id: Uuid::new_v4(),
            dataset_id: Some(dataset_id),
            run_info: None,
            user_id: None,
        };
        ops::pipeline_runs::create_pipeline_run(&db, pipeline_run)
            .await
            .unwrap();

        // Verify pipeline_run exists
        let status_before =
            ops::pipeline_runs::get_latest_pipeline_status(&db, "cognify_pipeline", dataset_id)
                .await
                .unwrap();
        assert!(
            status_before.is_some(),
            "pipeline run should exist before data deletion"
        );

        // Delete the data item (data-scoped)
        let result = svc
            .execute(&DeleteRequest {
                scope: DeleteScope::Data {
                    owner_id: owner,
                    data_id,
                    dataset_name: Some("pr_invalidate_ds".to_string()),
                    delete_dataset_if_empty: false,
                    tenant_id: None,
                },
                mode: DeleteMode::Soft,
                memory_only: false,
            })
            .await
            .expect("execute should succeed");

        assert_eq!(result.deleted_data, 1);
        assert_eq!(
            result.deleted_pipeline_runs, 1,
            "pipeline_runs row should be deleted"
        );

        // Verify pipeline_run is gone
        let status_after =
            ops::pipeline_runs::get_latest_pipeline_status(&db, "cognify_pipeline", dataset_id)
                .await
                .unwrap();
        assert!(
            status_after.is_none(),
            "the dataset's pipeline run history should be removed with the data"
        );
    }

    #[tokio::test]
    async fn test_dataset_deletion_preserves_pipeline_runs() {
        // Post-08-01: the `pipeline_runs.dataset_id` FK CASCADE has been
        // dropped (Python parity — Python's `pipeline_runs.dataset_id` is a
        // plain nullable column with no FK). The audit-trail row therefore
        // survives a dataset deletion; the orphaned row simply retains its
        // historical `dataset_id` value pointing at a now-deleted dataset.
        let (svc, storage, db) = make_service().await;
        let owner = Uuid::new_v4();
        let (dataset_id, _data_id) =
            seed_dataset_with_data(&db, &storage, owner, "pr_cascade_ds").await;

        // Insert a pipeline_runs row for this dataset
        let pipeline_run = cognee_database::PipelineRun {
            id: Uuid::new_v4(),
            created_at: chrono::Utc::now(),
            status: cognee_database::PipelineRunStatus::Completed,
            pipeline_run_id: Uuid::new_v4(),
            pipeline_name: "cognify_pipeline".to_string(),
            pipeline_id: Uuid::new_v4(),
            dataset_id: Some(dataset_id),
            run_info: None,
            user_id: None,
        };
        ops::pipeline_runs::create_pipeline_run(&db, pipeline_run)
            .await
            .unwrap();

        // Verify pipeline_run exists
        let status_before =
            ops::pipeline_runs::get_latest_pipeline_status(&db, "cognify_pipeline", dataset_id)
                .await
                .unwrap();
        assert!(
            status_before.is_some(),
            "pipeline run should exist before dataset deletion"
        );

        // Delete the dataset
        let result = svc
            .execute(&DeleteRequest {
                scope: DeleteScope::Dataset {
                    owner_id: owner,
                    dataset_name: "pr_cascade_ds".to_string(),
                    tenant_id: None,
                },
                mode: DeleteMode::Soft,
                memory_only: false,
            })
            .await
            .expect("execute should succeed");

        assert_eq!(result.deleted_datasets, 1);

        // Post-08-01: pipeline_runs are NOT cascade-deleted (the FK is gone).
        // The audit row survives, still keyed by the now-orphaned dataset_id.
        let status_after =
            ops::pipeline_runs::get_latest_pipeline_status(&db, "cognify_pipeline", dataset_id)
                .await
                .unwrap();
        assert!(
            status_after.is_some(),
            "pipeline run should survive dataset deletion (no FK CASCADE post-08-01)"
        );
    }

    // ------------------------------------------------------------------
    // Search history cleanup tests
    // ------------------------------------------------------------------

    /// Helper: seed search history queries (and one result per query) for a user.
    async fn seed_search_history(
        db: &cognee_database::DatabaseConnection,
        user_id: Uuid,
        count: usize,
    ) {
        for i in 0..count {
            let query_id = ops::search_history::log_query(
                db,
                &format!("test query {i}"),
                "GRAPH_COMPLETION",
                Some(user_id),
                None,
            )
            .await
            .unwrap();
            ops::search_history::log_result(
                db,
                query_id,
                &format!("{{\"result\": {i}}}"),
                Some(user_id),
                None,
            )
            .await
            .unwrap();
        }
    }

    #[tokio::test]
    async fn user_scoped_delete_keeps_search_history() {
        let (svc, storage, db) = make_service().await;
        let user_a = Uuid::new_v4();
        let user_b = Uuid::new_v4();

        // Seed datasets so the user-scoped delete has something to resolve
        seed_dataset_with_data(&db, &storage, user_a, "sh_user_a_ds").await;
        seed_dataset_with_data(&db, &storage, user_b, "sh_user_b_ds").await;

        // Seed search history for both users
        seed_search_history(&db, user_a, 3).await;
        seed_search_history(&db, user_b, 2).await;

        // Verify initial counts
        let count_a = ops::search_history::count_queries_by_user(&db, user_a)
            .await
            .unwrap();
        let count_b = ops::search_history::count_queries_by_user(&db, user_b)
            .await
            .unwrap();
        assert_eq!(count_a, 3);
        assert_eq!(count_b, 2);

        // Delete user A
        let result = svc
            .execute(&DeleteRequest {
                scope: DeleteScope::User {
                    owner_id: user_a,
                    tenant_id: None,
                },
                mode: DeleteMode::Soft,
                memory_only: false,
            })
            .await
            .expect("execute should succeed");

        // Python's `delete_all` never deletes search history
        // (`datasets.py:316-323@37f788bd2`), and the history table has no
        // tenant: clearing it from a tenant-scoped `User` delete would reach
        // the user's other tenants.
        assert_eq!(result.deleted_search_queries, 0);
        assert_eq!(result.deleted_datasets, 1);

        let count_a_after = ops::search_history::count_queries_by_user(&db, user_a)
            .await
            .unwrap();
        assert_eq!(
            count_a_after, 3,
            "user A's search history must survive a User-scoped delete"
        );

        // User B's search history should remain
        let count_b_after = ops::search_history::count_queries_by_user(&db, user_b)
            .await
            .unwrap();
        assert_eq!(
            count_b_after, 2,
            "user B's search history should be untouched"
        );
    }

    #[tokio::test]
    async fn all_scoped_delete_clears_all_search_history() {
        let (svc, storage, db) = make_service().await;
        let user_a = Uuid::new_v4();
        let user_b = Uuid::new_v4();

        seed_dataset_with_data(&db, &storage, user_a, "sh_all_a_ds").await;
        seed_dataset_with_data(&db, &storage, user_b, "sh_all_b_ds").await;

        seed_search_history(&db, user_a, 3).await;
        seed_search_history(&db, user_b, 2).await;

        let total_before = ops::search_history::count_all_queries(&db).await.unwrap();
        assert_eq!(total_before, 5);

        let result = svc
            .execute(&DeleteRequest {
                scope: DeleteScope::All,
                mode: DeleteMode::Soft,
                memory_only: false,
            })
            .await
            .expect("execute should succeed");

        assert_eq!(result.deleted_search_queries, 5);

        let total_after = ops::search_history::count_all_queries(&db).await.unwrap();
        assert_eq!(
            total_after, 0,
            "all search history should be deleted after All-scoped delete"
        );
    }

    #[tokio::test]
    async fn dataset_scoped_delete_does_not_touch_search_history() {
        let (svc, storage, db) = make_service().await;
        let owner = Uuid::new_v4();

        seed_dataset_with_data(&db, &storage, owner, "sh_ds_notouch").await;
        seed_search_history(&db, owner, 4).await;

        let count_before = ops::search_history::count_queries_by_user(&db, owner)
            .await
            .unwrap();
        assert_eq!(count_before, 4);

        let result = svc
            .execute(&DeleteRequest {
                scope: DeleteScope::Dataset {
                    owner_id: owner,
                    dataset_name: "sh_ds_notouch".to_string(),
                    tenant_id: None,
                },
                mode: DeleteMode::Soft,
                memory_only: false,
            })
            .await
            .expect("execute should succeed");

        assert_eq!(
            result.deleted_search_queries, 0,
            "dataset-scoped delete should not touch search history"
        );

        let count_after = ops::search_history::count_queries_by_user(&db, owner)
            .await
            .unwrap();
        assert_eq!(
            count_after, 4,
            "search history should be untouched after dataset deletion"
        );
    }

    #[tokio::test]
    async fn preview_shows_search_history_count() {
        let (svc, storage, db) = make_service().await;
        let owner = Uuid::new_v4();

        seed_dataset_with_data(&db, &storage, owner, "sh_preview_ds").await;
        seed_search_history(&db, owner, 5).await;

        // User-scoped preview
        let preview = svc
            .preview(&DeleteRequest {
                scope: DeleteScope::User {
                    owner_id: owner,
                    tenant_id: None,
                },
                mode: DeleteMode::Soft,
                memory_only: false,
            })
            .await
            .expect("preview should succeed");

        assert_eq!(
            preview.search_queries_to_delete, 0,
            "a User-scoped delete never deletes search history"
        );

        // All-scoped preview
        let preview_all = svc
            .preview(&DeleteRequest {
                scope: DeleteScope::All,
                mode: DeleteMode::Soft,
                memory_only: false,
            })
            .await
            .expect("preview should succeed");

        assert_eq!(
            preview_all.search_queries_to_delete, 5,
            "preview should show correct search query count for All scope"
        );

        // Dataset-scoped preview should show 0
        let preview_ds = svc
            .preview(&DeleteRequest {
                scope: DeleteScope::Dataset {
                    owner_id: owner,
                    dataset_name: "sh_preview_ds".to_string(),
                    tenant_id: None,
                },
                mode: DeleteMode::Soft,
                memory_only: false,
            })
            .await
            .expect("preview should succeed");

        assert_eq!(
            preview_ds.search_queries_to_delete, 0,
            "dataset-scoped preview should show 0 search queries"
        );
    }

    // ------------------------------------------------------------------
    // Session prune tests
    // ------------------------------------------------------------------

    /// Minimal mock session store that tracks whether `prune()` was called.
    struct MockSessionStore {
        pruned: std::sync::Mutex<bool>,
    }

    impl MockSessionStore {
        fn new() -> Self {
            Self {
                pruned: std::sync::Mutex::new(false),
            }
        }

        fn was_pruned(&self) -> bool {
            *self.pruned.lock().expect("lock poison is unrecoverable")
        }
    }

    #[async_trait::async_trait]
    impl SessionStore for MockSessionStore {
        async fn create_qa_entry(
            &self,
            _session_id: &str,
            _user_id: Option<&str>,
            _question: &str,
            _answer: &str,
            _context: Option<&str>,
        ) -> Result<String, cognee_session::SessionError> {
            Ok("mock-qa-id".to_string())
        }

        async fn get_latest_qa_entries(
            &self,
            _session_id: &str,
            _user_id: Option<&str>,
            _last_n: usize,
        ) -> Result<Vec<cognee_session::SessionQAEntry>, cognee_session::SessionError> {
            Ok(vec![])
        }

        async fn get_all_qa_entries(
            &self,
            _session_id: &str,
            _user_id: Option<&str>,
        ) -> Result<Vec<cognee_session::SessionQAEntry>, cognee_session::SessionError> {
            Ok(vec![])
        }

        async fn delete_session(
            &self,
            _session_id: &str,
            _user_id: Option<&str>,
        ) -> Result<bool, cognee_session::SessionError> {
            Ok(true)
        }

        async fn delete_qa_entry(
            &self,
            _session_id: &str,
            _user_id: Option<&str>,
            _qa_id: &str,
        ) -> Result<bool, cognee_session::SessionError> {
            Ok(true)
        }

        async fn prune(&self) -> Result<(), cognee_session::SessionError> {
            *self.pruned.lock().expect("lock poison is unrecoverable") = true;
            Ok(())
        }

        async fn update_qa_entry(
            &self,
            _session_id: &str,
            _user_id: Option<&str>,
            _qa_id: &str,
            _updates: cognee_session::SessionQAUpdate,
        ) -> Result<bool, cognee_session::SessionError> {
            Ok(true)
        }
    }

    #[tokio::test]
    async fn delete_all_prunes_session_store() {
        let (svc, _storage, _db) = make_service().await;
        let session_store = Arc::new(MockSessionStore::new());
        let svc = svc.with_session_store(session_store.clone() as Arc<dyn SessionStore>);

        let result = svc
            .execute(&DeleteRequest {
                scope: DeleteScope::All,
                mode: DeleteMode::Soft,
                memory_only: false,
            })
            .await
            .expect("delete all should succeed");

        assert!(
            session_store.was_pruned(),
            "session store prune() should have been called"
        );
        assert!(
            result.pruned_sessions,
            "result should indicate sessions were pruned"
        );
    }

    #[tokio::test]
    async fn delete_dataset_does_not_prune_sessions() {
        let (svc, storage, db) = make_service().await;
        let session_store = Arc::new(MockSessionStore::new());
        let owner_id = Uuid::new_v4();
        let _ = seed_dataset_with_data(&db, &storage, owner_id, "test_ds").await;
        let svc = svc.with_session_store(session_store.clone() as Arc<dyn SessionStore>);

        let result = svc
            .execute(&DeleteRequest {
                scope: DeleteScope::Dataset {
                    owner_id,
                    dataset_name: "test_ds".to_string(),
                    tenant_id: None,
                },
                mode: DeleteMode::Soft,
                memory_only: false,
            })
            .await
            .expect("delete dataset should succeed");

        assert!(
            !session_store.was_pruned(),
            "session store prune() should NOT be called for dataset-scoped deletion"
        );
        assert!(
            !result.pruned_sessions,
            "result should indicate sessions were NOT pruned"
        );
    }

    #[tokio::test]
    async fn delete_all_without_session_store_skips_prune() {
        let (svc, _storage, _db) = make_service().await;
        // No session store configured

        let result = svc
            .execute(&DeleteRequest {
                scope: DeleteScope::All,
                mode: DeleteMode::Soft,
                memory_only: false,
            })
            .await
            .expect("delete all should succeed");

        assert!(
            !result.pruned_sessions,
            "result should indicate sessions were NOT pruned when no store is configured"
        );
    }

    // ------------------------------------------------------------------
    // No EdgeType graph-node sweep (SDK-709)
    // ------------------------------------------------------------------

    /// A Hard delete leaves alone a graph node that merely has the type
    /// `EdgeType`, with its vector point.
    ///
    /// Cognify never writes `EdgeType` graph nodes (it only vector-indexes
    /// them), so such a node can only be a user's own custom model named
    /// `EdgeType`. The former Hard sweep deleted every zero-degree `EdgeType`
    /// node whose `relationship_name` no edge used, with the
    /// `EdgeType_relationship_name` point of the same id, though no ledger row
    /// of the deleted dataset named either.
    #[tokio::test]
    async fn hard_delete_keeps_an_unowned_node_typed_edge_type() {
        let (svc, storage, db, graph_db, vector_db) = make_service_with_graph_vector().await;
        let owner = Uuid::new_v4();
        let (dataset_id, data_id) =
            seed_dataset_with_data(&db, &storage, owner, "edge_type_ds").await;

        // What the deleted dataset owns: one entity.
        let entity_slug = Uuid::new_v4();
        seed_provenance_nodes(
            &db,
            dataset_id,
            data_id,
            owner,
            &[entity_slug],
            "Entity",
            serde_json::json!(["name"]),
        )
        .await;
        graph_db
            .add_node_raw(serde_json::json!({
                "id": entity_slug.to_string(),
                "type": "Entity",
                "name": "Bob"
            }))
            .await
            .unwrap();

        // Not the dataset's: a zero-degree node of a custom `EdgeType` model,
        // whose `relationship_name` no edge uses, and a point of the same id.
        let edge_type_id = cognee_models::EdgeType::deterministic_id("works_at");
        graph_db
            .add_node_raw(serde_json::json!({
                "id": edge_type_id.to_string(),
                "type": "EdgeType",
                "relationship_name": "works_at"
            }))
            .await
            .unwrap();
        vector_db
            .create_collection(EDGE_TYPE_DATA_TYPE, EDGE_TYPE_FIELD, 3)
            .await
            .unwrap();
        vector_db
            .index_points(
                EDGE_TYPE_DATA_TYPE,
                EDGE_TYPE_FIELD,
                &[cognee_vector::VectorPoint::new(
                    edge_type_id,
                    vec![1.0, 0.0, 0.0],
                )],
            )
            .await
            .unwrap();
        assert_eq!(graph_db.edge_count(), 0);

        let result = svc
            .execute(&DeleteRequest {
                scope: DeleteScope::Dataset {
                    owner_id: owner,
                    dataset_name: "edge_type_ds".to_string(),
                    tenant_id: None,
                },
                mode: DeleteMode::Hard,
                memory_only: false,
            })
            .await
            .expect("execute should succeed");

        assert!(
            !graph_db.has_node(&entity_slug.to_string()).await.unwrap(),
            "the dataset's own entity is deleted"
        );
        assert_eq!(
            result.deleted_orphan_edge_types, 0,
            "no delete sweeps EdgeType graph nodes"
        );
        assert!(
            graph_db.has_node(&edge_type_id.to_string()).await.unwrap(),
            "a node no row of the deleted dataset names survives a Hard delete"
        );
        assert_eq!(
            vector_db
                .collection_size(EDGE_TYPE_DATA_TYPE, EDGE_TYPE_FIELD)
                .await
                .unwrap(),
            1,
            "and so does the point of its id"
        );
    }

    // ------------------------------------------------------------------
    // delete_dataset_if_empty flag tests
    // ------------------------------------------------------------------

    #[tokio::test]
    async fn delete_data_with_flag_deletes_empty_dataset() {
        let (svc, storage, db) = make_service().await;
        let owner = Uuid::new_v4();
        let (_dataset_id, data_id) =
            seed_dataset_with_data(&db, &storage, owner, "auto_del_ds").await;

        let result = svc
            .execute(&DeleteRequest {
                scope: DeleteScope::Data {
                    owner_id: owner,
                    data_id,
                    dataset_name: Some("auto_del_ds".to_string()),
                    delete_dataset_if_empty: true,
                    tenant_id: None,
                },
                mode: DeleteMode::Soft,
                memory_only: false,
            })
            .await
            .expect("execute should succeed");

        assert_eq!(result.deleted_data, 1, "data should be deleted");
        assert_eq!(
            result.deleted_datasets, 1,
            "dataset should be auto-deleted because it became empty"
        );

        // Verify the dataset is actually gone from the DB
        let ds = cognee_database::IngestDb::get_dataset_by_name_in_tenant(
            &*db,
            "auto_del_ds",
            owner,
            None,
        )
        .await
        .unwrap();
        assert!(ds.is_none(), "dataset should be gone from DB");
    }

    #[tokio::test]
    async fn delete_data_with_flag_keeps_nonempty_dataset() {
        let (svc, storage, db) = make_service().await;
        let owner = Uuid::new_v4();

        // Create one dataset with two data items
        let dataset = Dataset::new("multi_data_ds".to_string(), owner, None, Uuid::new_v4());
        let dataset_id = dataset.id;
        ops::datasets::create_dataset(&db, dataset).await.unwrap();

        let loc1 = storage.store(b"content one", "one.txt").await.unwrap();
        let data_id_1 = Uuid::new_v4();
        let data1 = Data::builder(
            data_id_1,
            "one.txt",
            loc1,
            "file://one.txt",
            "txt",
            "text/plain",
            "hash_one",
            owner,
        )
        .build();
        ops::data::create_data(&db, data1).await.unwrap();
        ops::datasets::attach_data_to_dataset(&db, dataset_id, data_id_1)
            .await
            .unwrap();

        let loc2 = storage.store(b"content two", "two.txt").await.unwrap();
        let data_id_2 = Uuid::new_v4();
        let data2 = Data::builder(
            data_id_2,
            "two.txt",
            loc2,
            "file://two.txt",
            "txt",
            "text/plain",
            "hash_two",
            owner,
        )
        .build();
        ops::data::create_data(&db, data2).await.unwrap();
        ops::datasets::attach_data_to_dataset(&db, dataset_id, data_id_2)
            .await
            .unwrap();

        // Delete one data item with the flag set
        let result = svc
            .execute(&DeleteRequest {
                scope: DeleteScope::Data {
                    owner_id: owner,
                    data_id: data_id_1,
                    dataset_name: Some("multi_data_ds".to_string()),
                    delete_dataset_if_empty: true,
                    tenant_id: None,
                },
                mode: DeleteMode::Soft,
                memory_only: false,
            })
            .await
            .expect("execute should succeed");

        assert_eq!(result.deleted_data, 1, "data should be deleted");
        assert_eq!(
            result.deleted_datasets, 0,
            "dataset should survive because it still has data_id_2"
        );

        // Verify the dataset still exists
        let ds = cognee_database::IngestDb::get_dataset_by_name_in_tenant(
            &*db,
            "multi_data_ds",
            owner,
            None,
        )
        .await
        .unwrap();
        assert!(ds.is_some(), "dataset should still exist in DB");
    }

    #[tokio::test]
    async fn delete_data_without_flag_keeps_empty_dataset() {
        let (svc, storage, db) = make_service().await;
        let owner = Uuid::new_v4();
        let (_dataset_id, data_id) =
            seed_dataset_with_data(&db, &storage, owner, "no_flag_ds").await;

        let result = svc
            .execute(&DeleteRequest {
                scope: DeleteScope::Data {
                    owner_id: owner,
                    data_id,
                    dataset_name: Some("no_flag_ds".to_string()),
                    delete_dataset_if_empty: false,
                    tenant_id: None,
                },
                mode: DeleteMode::Soft,
                memory_only: false,
            })
            .await
            .expect("execute should succeed");

        assert_eq!(result.deleted_data, 1, "data should be deleted");
        assert_eq!(
            result.deleted_datasets, 0,
            "dataset should survive because flag is false"
        );

        // Verify the dataset still exists (even though it's now empty)
        let ds = cognee_database::IngestDb::get_dataset_by_name_in_tenant(
            &*db,
            "no_flag_ds",
            owner,
            None,
        )
        .await
        .unwrap();
        assert!(
            ds.is_some(),
            "dataset should still exist despite being empty"
        );
    }

    // ------------------------------------------------------------------
    // DeleteDb::get_dataset_by_name_in_tenant is tenant-strict
    // ------------------------------------------------------------------

    #[tokio::test]
    async fn delete_db_by_name_lookup_is_tenant_strict() {
        use cognee_database::DeleteDb;

        let db = cognee_database::connect("sqlite::memory:").await.unwrap();
        cognee_database::initialize(&db).await.unwrap();

        let owner = Uuid::new_v4();
        let tenant_a = Uuid::new_v4();
        let tenant_b = Uuid::new_v4();

        // Create two datasets with the same name and owner but different tenants.
        let ds_a = Dataset::new(
            "shared_name".to_string(),
            owner,
            Some(tenant_a),
            Uuid::new_v4(),
        );
        let ds_b = Dataset::new(
            "shared_name".to_string(),
            owner,
            Some(tenant_b),
            Uuid::new_v4(),
        );
        ops::datasets::create_dataset(&db, ds_a.clone())
            .await
            .unwrap();
        ops::datasets::create_dataset(&db, ds_b.clone())
            .await
            .unwrap();

        // `None` matches only a tenant-less row: with only tenanted rows it
        // finds nothing (strict, `get_dataset_ids.py:34@37f788bd2`).
        let none_yet = db
            .get_dataset_by_name_in_tenant("shared_name", owner, None)
            .await
            .unwrap();
        assert!(
            none_yet.is_none(),
            "a tenant-less lookup must not return a tenanted row"
        );

        // With tenant_a, only the first dataset is returned.
        let found_a = db
            .get_dataset_by_name_in_tenant("shared_name", owner, Some(tenant_a))
            .await
            .unwrap();
        assert_eq!(
            found_a.as_ref().map(|d| d.id),
            Some(ds_a.id),
            "should find tenant_a's dataset"
        );

        // With tenant_b, only the second dataset is returned.
        let found_b = db
            .get_dataset_by_name_in_tenant("shared_name", owner, Some(tenant_b))
            .await
            .unwrap();
        assert_eq!(
            found_b.as_ref().map(|d| d.id),
            Some(ds_b.id),
            "should find tenant_b's dataset"
        );

        // With a nonexistent tenant_id, nothing is returned.
        let found_none = db
            .get_dataset_by_name_in_tenant("shared_name", owner, Some(Uuid::new_v4()))
            .await
            .unwrap();
        assert!(
            found_none.is_none(),
            "should find no dataset for unknown tenant"
        );

        // Add a tenant-less row: `None` now finds exactly it.
        let ds_none = Dataset::new("shared_name".to_string(), owner, None, Uuid::new_v4());
        ops::datasets::create_dataset(&db, ds_none.clone())
            .await
            .unwrap();
        let found_tenantless = db
            .get_dataset_by_name_in_tenant("shared_name", owner, None)
            .await
            .unwrap();
        assert_eq!(
            found_tenantless.map(|d| d.id),
            Some(ds_none.id),
            "`None` must resolve exactly the tenant-less row"
        );
    }

    // ------------------------------------------------------------------
    // Memory-only tests (task 18)
    // ------------------------------------------------------------------

    /// Verify that `memory_only: true` removes graph/vector artifacts but
    /// leaves the `Dataset` row, `Data` row, and stored file intact.
    #[tokio::test]
    async fn memory_only_dataset_preserves_rows_and_files() {
        let (svc, storage, db, graph_db, vector_db) = make_service_with_graph_vector().await;
        let owner = Uuid::new_v4();
        let (dataset_id, data_id) =
            seed_dataset_with_data(&db, &storage, owner, "memory_only_ds").await;

        // Seed provenance nodes + graph/vector artifacts.
        let slug = Uuid::new_v4();
        seed_provenance_nodes(
            &db,
            dataset_id,
            data_id,
            owner,
            &[slug],
            "Entity",
            serde_json::json!(["name"]),
        )
        .await;
        graph_db
            .add_node_raw(serde_json::json!({"id": slug.to_string(), "name": "TestNode"}))
            .await
            .unwrap();
        vector_db
            .create_collection("Entity", "name", 3)
            .await
            .unwrap();
        vector_db
            .index_points(
                "Entity",
                "name",
                &[cognee_vector::VectorPoint::new(slug, vec![1.0, 0.0, 0.0])],
            )
            .await
            .unwrap();

        // Seed pipeline_status with BOTH an add_pipeline and a cognify_pipeline
        // entry keyed by this dataset. Python's `_forget_dataset_memory` removes
        // the dataset_id entry from EVERY pipeline on each Data record.
        let dataset_id_hex = cognee_database::uuid_hex::to_hex(dataset_id);
        let status_json = serde_json::json!({
            "add_pipeline": { dataset_id_hex.clone(): "DATASET_PROCESSING_COMPLETED" },
            "cognify_pipeline": { dataset_id_hex.clone(): "DATASET_PROCESSING_COMPLETED" },
        });
        let data_rec = ops::data::get_data(&db, data_id).await.unwrap().unwrap();
        ops::data::update_data(
            &db,
            Data {
                pipeline_status: Some(status_json.to_string()),
                ..data_rec
            },
        )
        .await
        .unwrap();

        let result = svc
            .execute(&DeleteRequest {
                scope: DeleteScope::Dataset {
                    owner_id: owner,
                    dataset_name: "memory_only_ds".to_string(),
                    tenant_id: None,
                },
                mode: DeleteMode::Soft,
                memory_only: true,
            })
            .await
            .expect("memory-only execute should succeed");

        // Graph/vector cleared.
        assert_eq!(
            result.deleted_graph_nodes, 1,
            "graph node should be cleared"
        );
        assert_eq!(
            result.deleted_vector_points, 1,
            "vector point should be cleared"
        );

        // No relational rows deleted.
        assert_eq!(result.deleted_datasets, 0, "dataset must not be deleted");
        assert_eq!(result.deleted_data, 0, "data must not be deleted");
        assert_eq!(
            result.deleted_storage_files, 0,
            "storage file must not be deleted"
        );

        // Dataset row still exists in the DB.
        let ds_still = cognee_database::IngestDb::get_dataset_by_name_in_tenant(
            &*db,
            "memory_only_ds",
            owner,
            None,
        )
        .await
        .unwrap();
        assert!(
            ds_still.is_some(),
            "Dataset row must survive memory-only forget"
        );

        // Data row still exists.
        let data_still = ops::data::get_data(&db, data_id).await.unwrap();
        assert!(
            data_still.is_some(),
            "Data row must survive memory-only forget"
        );

        // Python parity (`_forget_dataset_memory`): the dataset_id entry is
        // removed from EVERY pipeline on the Data record (add + cognify). Both
        // inner maps become empty, so the whole pipeline_status is cleared.
        let ps = data_still.unwrap().pipeline_status;
        let cleared = match ps {
            None => true,
            Some(s) => {
                let v: serde_json::Value = serde_json::from_str(&s).unwrap();
                let add_has = v
                    .get("add_pipeline")
                    .and_then(|p| p.as_object())
                    .map(|m| m.contains_key(&dataset_id_hex))
                    .unwrap_or(false);
                let cog_has = v
                    .get("cognify_pipeline")
                    .and_then(|p| p.as_object())
                    .map(|m| m.contains_key(&dataset_id_hex))
                    .unwrap_or(false);
                !add_has && !cog_has
            }
        };
        assert!(
            cleared,
            "dataset_id entry must be removed from ALL pipelines (add + cognify) on the data record"
        );
    }

    /// Verify that `memory_only: true` on a data-item scope also preserves
    /// the `Data` row and `Dataset` row.
    #[tokio::test]
    async fn memory_only_data_item_preserves_rows() {
        let (svc, storage, db, _graph_db, _vector_db) = make_service_with_graph_vector().await;
        let owner = Uuid::new_v4();
        let (dataset_id, data_id) =
            seed_dataset_with_data(&db, &storage, owner, "memory_only_item_ds").await;

        // Add a SECOND data item to the same dataset (a sibling) to prove the
        // data-item path only touches the targeted record, not the whole
        // dataset (Python `_forget_data_memory` filters on `Data.id == data_id`).
        let sibling_loc = storage.store(b"sibling", "sibling.txt").await.unwrap();
        let sibling_id = Uuid::new_v4();
        let sibling = Data::builder(
            sibling_id,
            "sibling.txt",
            sibling_loc,
            "file://sibling.txt",
            "txt",
            "text/plain",
            "sibling_hash",
            owner,
        )
        .build();
        ops::data::create_data(&db, sibling).await.unwrap();
        ops::datasets::attach_data_to_dataset(&db, dataset_id, sibling_id)
            .await
            .unwrap();

        let dataset_id_hex = cognee_database::uuid_hex::to_hex(dataset_id);
        // Target record: keep add_pipeline, remove only cognify_pipeline.
        let target_status = serde_json::json!({
            "add_pipeline": { dataset_id_hex.clone(): "DATASET_PROCESSING_COMPLETED" },
            "cognify_pipeline": { dataset_id_hex.clone(): "DATASET_PROCESSING_COMPLETED" },
        });
        let target_rec = ops::data::get_data(&db, data_id).await.unwrap().unwrap();
        ops::data::update_data(
            &db,
            Data {
                pipeline_status: Some(target_status.to_string()),
                ..target_rec
            },
        )
        .await
        .unwrap();
        // Sibling record: cognify status must be left untouched.
        let sibling_status = serde_json::json!({
            "cognify_pipeline": { dataset_id_hex.clone(): "DATASET_PROCESSING_COMPLETED" },
        });
        let sibling_rec = ops::data::get_data(&db, sibling_id).await.unwrap().unwrap();
        ops::data::update_data(
            &db,
            Data {
                pipeline_status: Some(sibling_status.to_string()),
                ..sibling_rec
            },
        )
        .await
        .unwrap();

        let result = svc
            .execute(&DeleteRequest {
                scope: DeleteScope::Data {
                    owner_id: owner,
                    data_id,
                    dataset_name: Some("memory_only_item_ds".to_string()),
                    delete_dataset_if_empty: false,
                    tenant_id: None,
                },
                mode: DeleteMode::Soft,
                memory_only: true,
            })
            .await
            .expect("memory-only data-item execute should succeed");

        // No relational rows deleted.
        assert_eq!(result.deleted_data, 0, "data must not be deleted");
        assert_eq!(result.deleted_datasets, 0, "dataset must not be deleted");
        assert_eq!(
            result.deleted_storage_files, 0,
            "storage file must not be deleted"
        );

        // Dataset row still exists.
        let ds_still = cognee_database::IngestDb::get_dataset_by_name_in_tenant(
            &*db,
            "memory_only_item_ds",
            owner,
            None,
        )
        .await
        .unwrap();
        assert!(
            ds_still.is_some(),
            "Dataset row must survive data-item memory-only forget"
        );

        // Data row still exists.
        let data_still = ops::data::get_data(&db, data_id).await.unwrap();
        assert!(
            data_still.is_some(),
            "Data row must survive data-item memory-only forget"
        );

        // Target record: cognify removed, add_pipeline preserved.
        let target_after: serde_json::Value =
            serde_json::from_str(data_still.unwrap().pipeline_status.as_deref().unwrap()).unwrap();
        assert!(
            target_after.get("cognify_pipeline").is_none(),
            "cognify_pipeline must be removed from the targeted data record"
        );
        assert!(
            target_after
                .get("add_pipeline")
                .and_then(|p| p.as_object())
                .map(|m| m.contains_key(&dataset_id_hex))
                .unwrap_or(false),
            "add_pipeline status must be preserved on the targeted data record"
        );

        // Sibling record: cognify status untouched (data-item path is scoped).
        let sibling_after: serde_json::Value = serde_json::from_str(
            ops::data::get_data(&db, sibling_id)
                .await
                .unwrap()
                .unwrap()
                .pipeline_status
                .as_deref()
                .unwrap(),
        )
        .unwrap();
        assert!(
            sibling_after
                .get("cognify_pipeline")
                .and_then(|p| p.as_object())
                .map(|m| m.contains_key(&dataset_id_hex))
                .unwrap_or(false),
            "sibling data record's cognify status must NOT be cleared by a data-item forget"
        );
    }

    /// Regression test for Item 3 (B6.6): when the Data row is absent (custom
    /// graph model or orphaned graph data), `DeleteScope::Data` must succeed and
    /// return a best-effort cleanup result rather than a validation error.
    ///
    /// Python parity: `datasets.py:253-273@37f788bd2`.
    #[tokio::test]
    async fn delete_data_without_relational_row_returns_success() {
        let (svc, _storage, _db) = make_service().await;
        let owner = Uuid::new_v4();
        let ghost_data_id = Uuid::new_v4();

        // No dataset row, no data row — only the IDs exist.
        let result = svc
            .execute(&DeleteRequest {
                scope: DeleteScope::Data {
                    owner_id: owner,
                    data_id: ghost_data_id,
                    dataset_name: None,
                    delete_dataset_if_empty: false,
                    tenant_id: None,
                },
                mode: DeleteMode::Soft,
                memory_only: false,
            })
            .await
            .expect("should succeed for a data_id with no relational row (custom graph model)");

        // The core cleanup paths ran without error.  The call must not return a
        // Validation error — that is the key invariant.  `deleted_data` may be
        // 1 even when no relational row existed because the delete pipeline
        // attempts a best-effort relational DELETE and increments the counter
        // regardless of the underlying row count (SQLite DELETE WHERE succeeds
        // on a non-existent row with 0 rows affected, but still counted as
        // one delete attempt).
        assert!(
            result.deleted_data <= 1,
            "unexpected large deletion count for a ghost data_id: deleted_data={}",
            result.deleted_data
        );
    }

    /// The delete path *recomputes* the legacy `Triplet` point id from the
    /// ledger row. Cognify no longer writes `Triplet_text` (SDK-1115), but
    /// databases written by earlier versions still hold those rows, and a
    /// recompute that drifts from `Triplet::new` would issue a delete for a
    /// point that was never written while the real one survives forever.
    ///
    /// The ledger row is the shape cognify's `semantic_edge_provenance_rows`
    /// writes for a non-`contains` edge: `relationship_name` holds the
    /// relationship name, never the description, and the description rides
    /// along in `attributes.edge_text`. The description stays out of the id.
    #[test]
    fn triplet_vector_id_recomputes_the_legacy_triplet_point_id() {
        let source = Uuid::new_v4();
        let target = Uuid::new_v4();

        for edge_text in ["employed by since 2019", ""] {
            let row = GraphEdge {
                id: Uuid::new_v4(),
                slug: Uuid::new_v4(),
                user_id: Uuid::new_v4(),
                data_id: Uuid::new_v4(),
                dataset_id: Uuid::new_v4(),
                pipeline_run_id: None,
                source_node_id: source,
                destination_node_id: target,
                relationship_name: "works_at".to_string(),
                label: Some("works_at".to_string()),
                attributes: Some(serde_json::json!({ "edge_text": edge_text })),
                created_at: chrono::Utc::now(),
            };
            assert_eq!(
                triplet_vector_id(&row),
                Triplet::new(
                    source,
                    target,
                    "works_at".to_string(),
                    "any text".to_string()
                )
                .id,
                "the delete must name the point `Triplet::new` derived (edge_text={edge_text:?})"
            );
        }
    }

    // ------------------------------------------------------------------
    // SDK-948: artifacts another dataset still references
    // ------------------------------------------------------------------

    /// Two datasets of one owner in one shared store. Each has one data item;
    /// `berlin` (an `Entity`, indexed on `name`) is named by both, `own_a` and
    /// `own_b` by one each. The graph holds the three nodes and the vector
    /// store their three `Entity_name` points.
    struct SharedEntityStore {
        svc: DeleteService,
        db: Arc<cognee_database::DatabaseConnection>,
        graph_db: Arc<MockGraphDB>,
        vector_db: Arc<MockVectorDB>,
        owner: Uuid,
        dataset_a: Uuid,
        data_a: Uuid,
        dataset_b: Uuid,
        berlin: Uuid,
        own_a: Uuid,
        own_b: Uuid,
    }

    impl SharedEntityStore {
        async fn new() -> Self {
            Self::with_storage(false).await
        }

        /// With `per_dataset_storage`, the service runs as under
        /// `ENABLE_BACKEND_ACCESS_CONTROL` (each dataset's store dropped whole).
        async fn with_storage(per_dataset_storage: bool) -> Self {
            let (svc, storage, db, graph_db, vector_db) = make_service_with_graph_vector().await;
            let svc = if per_dataset_storage {
                svc.with_dataset_storage(Arc::new(DroppingStorage))
            } else {
                svc
            };
            let owner = Uuid::new_v4();
            let (dataset_a, data_a) = seed_dataset_with_data(&db, &storage, owner, "ds_a").await;
            let (dataset_b, data_b) = seed_dataset_with_data(&db, &storage, owner, "ds_b").await;
            let (berlin, own_a, own_b) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
            for (dataset, data, slugs) in [
                (dataset_a, data_a, [berlin, own_a]),
                (dataset_b, data_b, [berlin, own_b]),
            ] {
                seed_provenance_nodes(
                    &db,
                    dataset,
                    data,
                    owner,
                    &slugs,
                    "Entity",
                    serde_json::json!(["name"]),
                )
                .await;
            }
            vector_db
                .create_collection("Entity", "name", 3)
                .await
                .unwrap();
            for slug in [berlin, own_a, own_b] {
                graph_db
                    .add_node_raw(serde_json::json!({"id": slug.to_string(), "name": "n"}))
                    .await
                    .unwrap();
                vector_db
                    .index_points(
                        "Entity",
                        "name",
                        &[cognee_vector::VectorPoint::new(slug, vec![1.0, 0.0, 0.0])],
                    )
                    .await
                    .unwrap();
            }
            Self {
                svc,
                db,
                graph_db,
                vector_db,
                owner,
                dataset_a,
                data_a,
                dataset_b,
                berlin,
                own_a,
                own_b,
            }
        }

        async fn graph_slugs(&self) -> BTreeSet<Uuid> {
            let (nodes, _) = self.graph_db.get_graph_data().await.unwrap();
            nodes
                .iter()
                .map(|(id, _)| Uuid::parse_str(id).unwrap())
                .collect()
        }

        async fn vector_slugs(&self) -> BTreeSet<Uuid> {
            self.vector_db
                .retrieve("Entity", "name", &[self.berlin, self.own_a, self.own_b])
                .await
                .unwrap()
                .into_iter()
                .map(|found| found.id)
                .collect()
        }

        fn dataset_request(&self, name: &str) -> DeleteRequest {
            DeleteRequest {
                scope: DeleteScope::Dataset {
                    owner_id: self.owner,
                    dataset_name: name.to_string(),
                    tenant_id: None,
                },
                mode: DeleteMode::Soft,
                memory_only: false,
            }
        }
    }

    /// Deleting dataset A keeps `berlin`, which dataset B still names, in the
    /// graph and the vector store (Python's `get_global_dataset_related_nodes`);
    /// only A's own node goes, and the preview says so. Deleting B then
    /// removes `berlin` with its last claimant.
    #[tokio::test]
    async fn dataset_delete_keeps_an_entity_another_dataset_names() {
        let store = SharedEntityStore::new().await;
        let request = store.dataset_request("ds_a");

        let preview = store.svc.preview(&request).await.unwrap();
        let result = store.svc.execute(&request).await.unwrap();

        let survivors: BTreeSet<Uuid> = [store.berlin, store.own_b].into_iter().collect();
        assert_eq!(store.graph_slugs().await, survivors);
        assert_eq!(store.vector_slugs().await, survivors);
        assert_eq!(
            (preview.graph_nodes_to_delete, result.deleted_graph_nodes),
            (1, 1)
        );
        assert_eq!(
            (
                preview.vector_points_to_delete,
                result.deleted_vector_points
            ),
            (1, 1)
        );
        // A's ledger rows go even for the artifact that stays.
        assert!(
            ops::graph_storage::get_nodes_by_dataset(&store.db, store.dataset_a)
                .await
                .unwrap()
                .is_empty()
        );

        store
            .svc
            .execute(&store.dataset_request("ds_b"))
            .await
            .unwrap();
        assert!(store.graph_slugs().await.is_empty());
        assert!(store.vector_slugs().await.is_empty());
    }

    /// Deleting A's data item keeps `berlin` for dataset B too (Python's
    /// `get_global_data_related_nodes(data_id, dataset_id=…)`).
    #[tokio::test]
    async fn data_delete_keeps_an_entity_another_dataset_names() {
        let store = SharedEntityStore::new().await;
        let request = DeleteRequest {
            scope: DeleteScope::DataInDataset {
                dataset_id: store.dataset_a,
                data_id: store.data_a,
                delete_dataset_if_empty: false,
            },
            mode: DeleteMode::Soft,
            memory_only: false,
        };

        let result = store.svc.execute(&request).await.unwrap();

        let survivors: BTreeSet<Uuid> = [store.berlin, store.own_b].into_iter().collect();
        assert_eq!(store.graph_slugs().await, survivors);
        assert_eq!(store.vector_slugs().await, survivors);
        assert_eq!(result.deleted_graph_nodes, 1);
        assert_eq!(
            ops::graph_storage::get_nodes_by_dataset(&store.db, store.dataset_b)
                .await
                .unwrap()
                .len(),
            2,
            "B's ledger rows are untouched"
        );
    }

    /// Deleting every dataset at once removes the shared entity: it is
    /// claimed only inside the deleted set, and counted once.
    #[tokio::test]
    async fn deleting_every_claimant_dataset_removes_the_shared_entity() {
        let store = SharedEntityStore::new().await;
        let request = DeleteRequest {
            scope: DeleteScope::User {
                owner_id: store.owner,
                tenant_id: None,
            },
            mode: DeleteMode::Soft,
            memory_only: false,
        };

        let preview = store.svc.preview(&request).await.unwrap();
        let result = store.svc.execute(&request).await.unwrap();

        assert!(store.graph_slugs().await.is_empty());
        assert!(store.vector_slugs().await.is_empty());
        assert_eq!(
            (preview.graph_nodes_to_delete, result.deleted_graph_nodes),
            (3, 3)
        );
        assert_eq!(
            (
                preview.vector_points_to_delete,
                result.deleted_vector_points
            ),
            (3, 3)
        );
    }

    /// The `EdgeType` point of a retrieval text both datasets' edges produce
    /// (every dataset's `is_part_of`) survives deleting one of them, and goes
    /// with the second.
    #[tokio::test]
    async fn dataset_delete_keeps_an_edge_type_point_another_dataset_needs() {
        let (svc, storage, db, _graph_db, vector_db) = make_service_with_graph_vector().await;
        let owner = Uuid::new_v4();
        for name in ["edge_a", "edge_b"] {
            let (dataset_id, data_id) = seed_dataset_with_data(&db, &storage, owner, name).await;
            seed_edges_returning(&db, dataset_id, data_id, owner, 1, "is_part_of").await;
        }
        let point = EdgeType::deterministic_id("is_part_of");
        vector_db
            .create_collection(EDGE_TYPE_DATA_TYPE, EDGE_TYPE_FIELD, 3)
            .await
            .unwrap();
        vector_db
            .index_points(
                EDGE_TYPE_DATA_TYPE,
                EDGE_TYPE_FIELD,
                &[cognee_vector::VectorPoint::new(point, vec![1.0, 0.0, 0.0])],
            )
            .await
            .unwrap();
        let request = |name: &str| DeleteRequest {
            scope: DeleteScope::Dataset {
                owner_id: owner,
                dataset_name: name.to_string(),
                tenant_id: None,
            },
            mode: DeleteMode::Soft,
            memory_only: false,
        };
        let exists = || async {
            !vector_db
                .retrieve(EDGE_TYPE_DATA_TYPE, EDGE_TYPE_FIELD, &[point])
                .await
                .unwrap()
                .is_empty()
        };

        let preview = svc.preview(&request("edge_a")).await.unwrap();
        let result = svc.execute(&request("edge_a")).await.unwrap();
        assert!(
            exists().await,
            "edge_b's is_part_of edge still needs the point"
        );
        assert_eq!(
            (
                preview.vector_points_to_delete,
                result.deleted_vector_points
            ),
            (0, 0)
        );

        let result = svc.execute(&request("edge_b")).await.unwrap();
        assert!(!exists().await);
        assert_eq!(result.deleted_vector_points, 1);
    }

    /// Per-dataset storage keeps Python's multi-user rule: each dataset has
    /// its own graph, so another dataset's row names a different physical
    /// node and does not protect this one. A data delete removes the item's
    /// `berlin` from the dataset's store.
    #[tokio::test]
    async fn per_dataset_storage_data_delete_ignores_other_datasets() {
        let store = SharedEntityStore::with_storage(true).await;
        let request = DeleteRequest {
            scope: DeleteScope::DataInDataset {
                dataset_id: store.dataset_a,
                data_id: store.data_a,
                delete_dataset_if_empty: false,
            },
            mode: DeleteMode::Soft,
            memory_only: false,
        };

        let result = store.svc.execute(&request).await.unwrap();

        assert_eq!(result.deleted_graph_nodes, 2);
        assert_eq!(
            store.graph_slugs().await,
            [store.own_b].into_iter().collect::<BTreeSet<_>>()
        );
    }

    /// Two datasets of one owner, `struct_a` and `struct_b`, each with one
    /// data item whose chunk and document are joined by a structural
    /// `is_part_of` row (nil `data_id`, slug keyed on the text alone, so both
    /// rows share it) that has a legacy `Triplet_text` point. Returns the
    /// service, the vector store, the owner, each dataset's
    /// `(dataset_id, data_id)` and the two structural rows.
    async fn seed_structural_triplet_datasets() -> (
        DeleteService,
        Arc<MockVectorDB>,
        Uuid,
        Vec<(Uuid, Uuid)>,
        Vec<GraphEdge>,
    ) {
        let (svc, storage, db, _graph_db, vector_db) = make_service_with_graph_vector().await;
        let owner = Uuid::new_v4();
        let mut items = Vec::new();
        let mut structural = Vec::new();
        for name in ["struct_a", "struct_b"] {
            let (dataset_id, data_id) = seed_dataset_with_data(&db, &storage, owner, name).await;
            let (chunk, document) = (Uuid::new_v4(), Uuid::new_v4());
            seed_provenance_nodes(
                &db,
                dataset_id,
                data_id,
                owner,
                &[chunk, document],
                "DocumentChunk",
                serde_json::json!([]),
            )
            .await;
            let edge = GraphEdge {
                id: Uuid::new_v4(),
                slug: EdgeType::deterministic_id("is_part_of"),
                user_id: owner,
                data_id: Uuid::nil(),
                dataset_id,
                pipeline_run_id: None,
                source_node_id: chunk,
                destination_node_id: document,
                relationship_name: "is_part_of".to_string(),
                label: None,
                attributes: None,
                created_at: chrono::Utc::now(),
            };
            ops::graph_storage::upsert_edges(&db, std::slice::from_ref(&edge))
                .await
                .unwrap();
            items.push((dataset_id, data_id));
            structural.push(edge);
        }
        seed_legacy_triplet_points(&vector_db, &structural).await;
        (svc, vector_db, owner, items, structural)
    }

    /// The `Triplet_text` point ids of `edges` still in `vector_db`.
    async fn surviving_triplets(vector_db: &MockVectorDB, edges: &[GraphEdge]) -> Vec<Uuid> {
        let ids: Vec<Uuid> = edges.iter().map(triplet_vector_id).collect();
        vector_db
            .retrieve(TRIPLET_DATA_TYPE, TRIPLET_FIELD, &ids)
            .await
            .unwrap()
            .into_iter()
            .map(|found| found.id)
            .collect()
    }

    /// Structural rows are keyed on their relationship text (`edge_slug`), so
    /// every dataset's `is_part_of` rows share one slug and a slug check alone
    /// would call A's own chunk-to-document edge shared with B. Its legacy
    /// `Triplet_text` point is one-to-one with the edge, and the edge leaves
    /// the graph with A's chunk, so the point goes; B's stays.
    #[tokio::test]
    async fn dataset_delete_drops_legacy_triplets_of_its_own_structural_edges() {
        let (svc, vector_db, owner, _items, structural) = seed_structural_triplet_datasets().await;
        let request = DeleteRequest {
            scope: DeleteScope::Dataset {
                owner_id: owner,
                dataset_name: "struct_a".to_string(),
                tenant_id: None,
            },
            mode: DeleteMode::Soft,
            memory_only: false,
        };

        let preview = svc.preview(&request).await.unwrap();
        let result = svc.execute(&request).await.unwrap();

        assert_eq!(
            surviving_triplets(&vector_db, &structural).await,
            vec![triplet_vector_id(&structural[1])]
        );
        // A's triplet point; the shared `is_part_of` EdgeType text has no
        // point here, and the nodes index no field.
        assert_eq!(
            (
                preview.vector_points_to_delete,
                result.deleted_vector_points
            ),
            (1, 1)
        );
    }

    /// The data-scoped delete drops the legacy `Triplet_text` point of a
    /// structural row it removes, as the dataset delete does: the row leaves
    /// the ledger and its edge leaves the graph with the item's chunk.
    /// Python's cognify indexed a triplet for every graph edge, structural
    /// ones included (`_create_triplets_from_graph`), so a store it built has
    /// them. The other dataset's point stays.
    #[tokio::test]
    async fn data_delete_drops_legacy_triplets_of_its_structural_edges() {
        let (svc, vector_db, _owner, items, structural) = seed_structural_triplet_datasets().await;
        let (dataset_id, data_id) = items[0];
        let request = DeleteRequest {
            scope: DeleteScope::DataInDataset {
                dataset_id,
                data_id,
                delete_dataset_if_empty: false,
            },
            mode: DeleteMode::Soft,
            memory_only: false,
        };

        let result = svc.execute(&request).await.unwrap();

        assert_eq!(
            surviving_triplets(&vector_db, &structural).await,
            vec![triplet_vector_id(&structural[1])]
        );
        assert_eq!(result.deleted_vector_points, 1);
    }

    // ------------------------------------------------------------------
    // SDK-709 / SDK-1879: the `EdgeType` points of edges that cascade with
    // a deleted node
    // ------------------------------------------------------------------

    /// Index one `EdgeType_relationship_name` point per text, creating the
    /// collection when it is missing, and return the point ids.
    async fn seed_edge_type_points(vector_db: &MockVectorDB, texts: &[&str]) -> Vec<Uuid> {
        if !vector_db
            .has_collection(EDGE_TYPE_DATA_TYPE, EDGE_TYPE_FIELD)
            .await
            .unwrap()
        {
            vector_db
                .create_collection(EDGE_TYPE_DATA_TYPE, EDGE_TYPE_FIELD, 3)
                .await
                .unwrap();
        }
        let ids: Vec<Uuid> = texts
            .iter()
            .map(|text| EdgeType::deterministic_id(text))
            .collect();
        let points: Vec<cognee_vector::VectorPoint> = ids
            .iter()
            .map(|id| cognee_vector::VectorPoint::new(*id, vec![1.0, 0.0, 0.0]))
            .collect();
        vector_db
            .index_points(EDGE_TYPE_DATA_TYPE, EDGE_TYPE_FIELD, &points)
            .await
            .unwrap();
        ids
    }

    async fn edge_type_point_exists(vector_db: &MockVectorDB, point: Uuid) -> bool {
        !vector_db
            .retrieve(EDGE_TYPE_DATA_TYPE, EDGE_TYPE_FIELD, &[point])
            .await
            .unwrap()
            .is_empty()
    }

    async fn add_graph_node(graph_db: &dyn GraphDBTrait, id: Uuid, node_type: &str) {
        graph_db
            .add_node_raw(serde_json::json!({
                "id": id.to_string(),
                "type": node_type,
                "name": format!("n-{id}"),
            }))
            .await
            .unwrap();
    }

    fn edge_text(text: &str) -> Option<HashMap<std::borrow::Cow<'static, str>, serde_json::Value>> {
        Some(HashMap::from([(
            std::borrow::Cow::Borrowed("edge_text"),
            serde_json::json!(text),
        )]))
    }

    fn dataset_request(owner: Uuid, name: &str, mode: DeleteMode) -> DeleteRequest {
        DeleteRequest {
            scope: DeleteScope::Dataset {
                owner_id: owner,
                dataset_name: name.to_string(),
                tenant_id: None,
            },
            mode,
            memory_only: false,
        }
    }

    /// The graph store a cascade test runs on: the in-memory mock, whose
    /// `find_edge_type_points_in_use` is its own in-memory override, or a
    /// real embedded Ladybug store in a temp directory, which answers both
    /// reads the delete asks (`get_incident_edges`,
    /// `find_edge_type_points_in_use`) with its native queries.
    #[derive(Clone, Copy, Debug)]
    enum Backend {
        Mock,
        Ladybug,
    }

    const BACKENDS: [Backend; 2] = [Backend::Mock, Backend::Ladybug];

    struct CascadeStore {
        svc: DeleteService,
        storage: Arc<MockStorage>,
        db: Arc<cognee_database::DatabaseConnection>,
        graph: Arc<dyn GraphDBTrait>,
        vector: Arc<MockVectorDB>,
        mock: Option<Arc<MockGraphDB>>,
        _dir: Option<tempfile::TempDir>,
    }

    impl CascadeStore {
        async fn new(backend: Backend) -> Self {
            Self::with_vector(backend, None).await
        }

        /// With `vector_override`, the service talks to that store instead of
        /// `self.vector` (which then only seeds and inspects points through
        /// the override's inner store, when it wraps it).
        async fn with_vector(backend: Backend, vector_override: Option<Arc<dyn VectorDB>>) -> Self {
            let db = connect("sqlite::memory:").await.unwrap();
            initialize(&db).await.unwrap();
            let db = Arc::new(db);
            let storage = Arc::new(MockStorage::new());
            let (graph, mock, dir): (Arc<dyn GraphDBTrait>, _, _) = match backend {
                Backend::Mock => {
                    let mock = Arc::new(MockGraphDB::new());
                    (mock.clone(), Some(mock), None)
                }
                Backend::Ladybug => {
                    let dir = tempfile::TempDir::new().unwrap();
                    let path = dir.path().join("graph.db");
                    let adapter = cognee_graph::LadybugAdapter::new(path.to_str().unwrap())
                        .await
                        .unwrap();
                    adapter.initialize().await.unwrap();
                    (Arc::new(adapter), None, Some(dir))
                }
            };
            let vector = Arc::new(MockVectorDB::new());
            let service_vector =
                vector_override.unwrap_or_else(|| vector.clone() as Arc<dyn VectorDB>);
            let svc = DeleteService::new(
                storage.clone() as Arc<dyn StorageTrait>,
                db.clone() as Arc<dyn DeleteDb>,
            )
            .with_graph_db(graph.clone())
            .with_vector_db(service_vector);
            Self {
                svc,
                storage,
                db,
                graph,
                vector,
                mock,
                _dir: dir,
            }
        }

        /// On the mock: the delete read the incident edges with the batched
        /// `get_incident_edges`, and, when `asked_in_use`, weighed the points
        /// with `find_edge_type_points_in_use`. (Neither call loads the
        /// graph: the mock answers both from memory. That `find_..._in_use`
        /// reads no node on a real store is the Ladybug case's to show, and
        /// `ladybug::tests::edge_type_points_in_use_reads_no_node_payload`.)
        fn assert_batched_reads(&self, asked_in_use: bool) {
            let Some(mock) = &self.mock else {
                return;
            };
            let calls = mock.get_call_log();
            assert!(calls.iter().any(|c| c == "get_incident_edges"), "{calls:?}");
            assert_eq!(
                calls.iter().any(|c| c == "find_edge_type_points_in_use"),
                asked_in_use,
                "{calls:?}"
            );
        }
    }

    /// SDK-1879: an ontology edge outlives its only row (dataset A's, not
    /// per-document), and later goes with its endpoints when dataset B, the
    /// last to name them, is deleted. No row names the edge by then, yet its
    /// `EdgeType` point goes with it. A legacy edge with no row that maps to
    /// the same point, its text differing only by case and spaces vs `_`,
    /// keeps the point instead: the graph, not only the ledger, is asked.
    #[tokio::test]
    async fn a_retained_ontology_edge_frees_its_point_when_an_endpoint_goes() {
        for backend in BACKENDS {
            for survivor in [None, Some("is_a"), Some("Is A")] {
                let s = CascadeStore::new(backend).await;
                let owner = Uuid::new_v4();
                let (dataset_a, data_a) =
                    seed_dataset_with_data(&s.db, &s.storage, owner, "a_ds").await;
                let (dataset_b, data_b) =
                    seed_dataset_with_data(&s.db, &s.storage, owner, "b_ds").await;
                let (fruit, food) = (Uuid::new_v4(), Uuid::new_v4());
                for (dataset, data) in [(dataset_a, data_a), (dataset_b, data_b)] {
                    seed_provenance_nodes(
                        &s.db,
                        dataset,
                        data,
                        owner,
                        &[fruit, food],
                        "EntityType",
                        serde_json::json!([]),
                    )
                    .await;
                }
                for id in [fruit, food] {
                    add_graph_node(&*s.graph, id, "EntityType").await;
                }
                let mut row = tenant_row(None, owner, dataset_a, data_a, (fruit, "is_a", food));
                row.attributes = Some(serde_json::json!({
                    "ontology_valid": "true",
                    "relationship_name": "is_a",
                }));
                ops::graph_storage::upsert_edges(&s.db, &[row])
                    .await
                    .unwrap();
                s.graph
                    .add_edge(&fruit.to_string(), &food.to_string(), "is_a", None)
                    .await
                    .unwrap();
                // A legacy edge between two nodes no row names.
                let (p, q) = (Uuid::new_v4(), Uuid::new_v4());
                if let Some(relationship) = survivor {
                    add_graph_node(&*s.graph, p, "Entity").await;
                    add_graph_node(&*s.graph, q, "EntityType").await;
                    s.graph
                        .add_edge(&p.to_string(), &q.to_string(), relationship, None)
                        .await
                        .unwrap();
                }
                let point = seed_edge_type_points(&s.vector, &["is_a"]).await[0];

                let first = s
                    .svc
                    .execute(&dataset_request(owner, "a_ds", DeleteMode::Soft))
                    .await
                    .unwrap();
                assert_eq!(first.deleted_vector_points, 0, "{backend:?}");
                assert!(
                    s.graph
                        .has_edge(&fruit.to_string(), &food.to_string(), "is_a")
                        .await
                        .unwrap(),
                    "B still names both endpoints: the ontology edge stays ({backend:?})"
                );
                assert!(edge_type_point_exists(&s.vector, point).await);

                let second = s
                    .svc
                    .execute(&dataset_request(owner, "b_ds", DeleteMode::Soft))
                    .await
                    .unwrap();
                assert!(!s.graph.has_node(&fruit.to_string()).await.unwrap());
                assert!(
                    !second.warnings.iter().any(|w| w.contains("EdgeType")),
                    "{backend:?}: {:?}",
                    second.warnings
                );
                assert_eq!(
                    edge_type_point_exists(&s.vector, point).await,
                    survivor.is_some(),
                    "{backend:?}, survivor: {survivor:?}"
                );
                assert_eq!(
                    second.deleted_vector_points,
                    usize::from(survivor.is_none()),
                    "{backend:?}, survivor: {survivor:?}"
                );
                s.assert_batched_reads(true);
            }
        }
    }

    /// A data-item delete weighs the edges that go with the item's nodes
    /// too: a legacy edge no row names, from the item's entity to a node that
    /// stays, takes its `EdgeType` point with it, unless an edge left in the
    /// graph (no row names it either) maps to the same point.
    #[tokio::test]
    async fn a_data_delete_frees_the_point_of_a_cascaded_legacy_edge() {
        for backend in BACKENDS {
            for survivor in [false, true] {
                let s = CascadeStore::new(backend).await;
                let owner = Uuid::new_v4();
                let (dataset_id, data_id) =
                    seed_dataset_with_data(&s.db, &s.storage, owner, "item_ds").await;
                let (alice, bob, carol) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
                seed_provenance_nodes(
                    &s.db,
                    dataset_id,
                    data_id,
                    owner,
                    &[alice],
                    "Entity",
                    serde_json::json!([]),
                )
                .await;
                for id in [alice, bob, carol] {
                    add_graph_node(&*s.graph, id, "Entity").await;
                }
                s.graph
                    .add_edge(
                        &alice.to_string(),
                        &bob.to_string(),
                        "likes",
                        edge_text("Alice likes Bob."),
                    )
                    .await
                    .unwrap();
                if survivor {
                    s.graph
                        .add_edge(
                            &carol.to_string(),
                            &bob.to_string(),
                            "likes",
                            edge_text("alice likes bob."),
                        )
                        .await
                        .unwrap();
                }
                let point = seed_edge_type_points(&s.vector, &["Alice likes Bob."]).await[0];

                let result = s
                    .svc
                    .execute(&DeleteRequest {
                        scope: DeleteScope::DataInDataset {
                            dataset_id,
                            data_id,
                            delete_dataset_if_empty: false,
                        },
                        mode: DeleteMode::Soft,
                        memory_only: false,
                    })
                    .await
                    .unwrap();

                assert!(!s.graph.has_node(&alice.to_string()).await.unwrap());
                assert!(s.graph.has_node(&bob.to_string()).await.unwrap());
                assert_eq!(
                    edge_type_point_exists(&s.vector, point).await,
                    survivor,
                    "{backend:?}, survivor: {survivor}"
                );
                assert_eq!(
                    result.deleted_vector_points,
                    usize::from(!survivor),
                    "{backend:?}, survivor: {survivor}"
                );
                assert!(
                    !result.warnings.iter().any(|w| w.contains("EdgeType")),
                    "{backend:?}: {:?}",
                    result.warnings
                );
                s.assert_batched_reads(true);
            }
        }
    }

    /// Two edges whose texts differ only by case share one `EdgeType` point.
    /// Deleting the dataset of one keeps the point while the other's edge is
    /// still in the graph (and while its row is in the ledger, which matches
    /// on point ids too, SDK-2001), and the second delete frees it.
    #[tokio::test]
    async fn a_point_shared_by_texts_differing_only_by_case_stays_while_one_survives() {
        for backend in BACKENDS {
            let s = CascadeStore::new(backend).await;
            let owner = Uuid::new_v4();
            let mut items = Vec::new();
            for (name, text) in [
                ("x_ds", "Alice uses SQLite."),
                ("y_ds", "alice uses sqlite."),
            ] {
                let (dataset_id, data_id) =
                    seed_dataset_with_data(&s.db, &s.storage, owner, name).await;
                let (alice, sqlite) = (Uuid::new_v4(), Uuid::new_v4());
                seed_provenance_nodes(
                    &s.db,
                    dataset_id,
                    data_id,
                    owner,
                    &[alice, sqlite],
                    "Entity",
                    serde_json::json!([]),
                )
                .await;
                let mut row = tenant_row(None, owner, dataset_id, data_id, (alice, "uses", sqlite));
                row.attributes = Some(serde_json::json!({ "edge_text": text }));
                ops::graph_storage::upsert_edges(&s.db, &[row])
                    .await
                    .unwrap();
                add_graph_node(&*s.graph, alice, "Entity").await;
                add_graph_node(&*s.graph, sqlite, "Entity").await;
                s.graph
                    .add_edge(
                        &alice.to_string(),
                        &sqlite.to_string(),
                        "uses",
                        edge_text(text),
                    )
                    .await
                    .unwrap();
                items.push(alice);
            }
            let point = seed_edge_type_points(&s.vector, &["Alice uses SQLite."]).await[0];
            assert_eq!(point, EdgeType::deterministic_id("alice uses sqlite."));

            let first = s
                .svc
                .execute(&dataset_request(owner, "x_ds", DeleteMode::Soft))
                .await
                .unwrap();
            assert!(!s.graph.has_node(&items[0].to_string()).await.unwrap());
            assert!(
                edge_type_point_exists(&s.vector, point).await,
                "y's edge still maps to the point ({backend:?})"
            );
            assert_eq!(first.deleted_vector_points, 0, "{backend:?}");

            let second = s
                .svc
                .execute(&dataset_request(owner, "y_ds", DeleteMode::Soft))
                .await
                .unwrap();
            assert!(!edge_type_point_exists(&s.vector, point).await);
            assert_eq!(second.deleted_vector_points, 1, "{backend:?}");
        }
    }

    /// What keeps the `EdgeType` point of the edge the Hard sweep removes.
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum SweepKeeper {
        /// Nothing: the point goes.
        Nothing,
        /// A ledger row of another dataset (in the same store) claims the
        /// text; its edge is not in the graph.
        LedgerRow,
        /// An edge left in the graph, named by no row, maps to the point (its
        /// text differs only by case).
        GraphEdge,
    }

    /// Seed the Hard sweep case: dataset `gone_ds` (no rows), dataset
    /// `kept_ds`, and in the graph a chunk with two edges and an entity whose
    /// only edge is the chunk's `contains` ("Alice likes tea."). No row names
    /// any of them, so the sweep removes the entity and that edge with it.
    /// Returns the owner, `kept_ds`'s ids, the entity and the two points
    /// (the `contains` text's, `is_part_of`'s).
    async fn seed_hard_sweep_case(
        s: &CascadeStore,
        keeper: SweepKeeper,
    ) -> (Uuid, (Uuid, Uuid), Uuid, Vec<Uuid>) {
        let owner = Uuid::new_v4();
        seed_dataset_with_data(&s.db, &s.storage, owner, "gone_ds").await;
        let (kept_dataset, kept_data) =
            seed_dataset_with_data(&s.db, &s.storage, owner, "kept_ds").await;
        let (chunk, doc, tea) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        add_graph_node(&*s.graph, chunk, "DocumentChunk").await;
        add_graph_node(&*s.graph, doc, "Document").await;
        add_graph_node(&*s.graph, tea, "Entity").await;
        s.graph
            .add_edge(&chunk.to_string(), &doc.to_string(), "is_part_of", None)
            .await
            .unwrap();
        s.graph
            .add_edge(
                &chunk.to_string(),
                &tea.to_string(),
                "contains",
                edge_text("Alice likes tea."),
            )
            .await
            .unwrap();
        match keeper {
            SweepKeeper::Nothing => {}
            SweepKeeper::LedgerRow => {
                let (src, dst) = (Uuid::new_v4(), Uuid::new_v4());
                seed_provenance_nodes(
                    &s.db,
                    kept_dataset,
                    kept_data,
                    owner,
                    &[src],
                    "Entity",
                    serde_json::json!([]),
                )
                .await;
                let mut row = tenant_row(None, owner, kept_dataset, kept_data, (src, "likes", dst));
                row.attributes = Some(serde_json::json!({ "edge_text": "Alice likes tea." }));
                ops::graph_storage::upsert_edges(&s.db, &[row])
                    .await
                    .unwrap();
            }
            SweepKeeper::GraphEdge => {
                // The doc's own edge, so neither endpoint is degree-one
                // after the sweep and both stay.
                s.graph
                    .add_edge(
                        &doc.to_string(),
                        &chunk.to_string(),
                        "mentions",
                        edge_text("alice likes tea."),
                    )
                    .await
                    .unwrap();
            }
        }
        let points = seed_edge_type_points(&s.vector, &["Alice likes tea.", "is_part_of"]).await;
        (owner, (kept_dataset, kept_data), tea, points)
    }

    /// The Hard sweep removes a degree-one entity no row names, and its one
    /// edge with it. The edge's `EdgeType` point goes too (SDK-709), counted
    /// in `deleted_orphan_edge_types`, unless a ledger row still claims its
    /// text or an edge left in the graph maps to it.
    #[tokio::test]
    async fn the_hard_sweep_frees_the_point_of_a_degree_one_nodes_edge() {
        for backend in BACKENDS {
            for keeper in [
                SweepKeeper::Nothing,
                SweepKeeper::LedgerRow,
                SweepKeeper::GraphEdge,
            ] {
                let s = CascadeStore::new(backend).await;
                let (owner, _, tea, points) = seed_hard_sweep_case(&s, keeper).await;

                let result = s
                    .svc
                    .execute(&dataset_request(owner, "gone_ds", DeleteMode::Hard))
                    .await
                    .unwrap();

                let kept = keeper != SweepKeeper::Nothing;
                assert!(!s.graph.has_node(&tea.to_string()).await.unwrap());
                assert_eq!(result.deleted_orphan_entities, 1, "{backend:?}, {keeper:?}");
                assert!(
                    !result.warnings.iter().any(|w| w.contains("EdgeType")),
                    "{backend:?}, {keeper:?}: {:?}",
                    result.warnings
                );
                assert_eq!(
                    edge_type_point_exists(&s.vector, points[0]).await,
                    kept,
                    "{backend:?}, {keeper:?}"
                );
                assert_eq!(
                    result.deleted_orphan_edge_types,
                    usize::from(!kept),
                    "{backend:?}, {keeper:?}"
                );
                assert!(
                    edge_type_point_exists(&s.vector, points[1]).await,
                    "the chunk's is_part_of edge stays ({backend:?}, {keeper:?})"
                );
                // A ledger claim settles it before the graph is asked.
                s.assert_batched_reads(keeper != SweepKeeper::LedgerRow);
            }
        }
    }

    /// Under per-dataset storage the Hard sweep of a data delete reaches one
    /// dataset's store, and only that dataset's ledger rows claim a text
    /// there: a row of another dataset (another store) does not keep the
    /// point of the edge the sweep removes; a row of the same dataset does.
    #[tokio::test]
    async fn per_dataset_storage_scopes_the_hard_sweeps_ledger_claims() {
        for backend in BACKENDS {
            for claim_in_same_dataset in [false, true] {
                let s = CascadeStore::new(backend).await;
                let svc = DeleteService::new(
                    s.storage.clone() as Arc<dyn StorageTrait>,
                    s.db.clone() as Arc<dyn DeleteDb>,
                )
                .with_graph_db(s.graph.clone())
                .with_vector_db(s.vector.clone() as Arc<dyn VectorDB>)
                .with_dataset_storage(Arc::new(DroppingStorage));
                let owner = Uuid::new_v4();
                let (swept_dataset, swept_data) =
                    seed_dataset_with_data(&s.db, &s.storage, owner, "swept_ds").await;
                let (_, keep_data) = {
                    // A second item of the swept dataset keeps it alive.
                    let data_id = Uuid::new_v4();
                    let location = s.storage.store(b"other", "other.txt").await.unwrap();
                    let data = Data::builder(
                        data_id,
                        "other.txt",
                        location,
                        "file://other.txt",
                        "txt",
                        "text/plain",
                        "hash_other",
                        owner,
                    )
                    .build();
                    ops::data::create_data(&s.db, data).await.unwrap();
                    ops::datasets::attach_data_to_dataset(&s.db, swept_dataset, data_id)
                        .await
                        .unwrap();
                    (swept_dataset, data_id)
                };
                let (other_dataset, other_data) =
                    seed_dataset_with_data(&s.db, &s.storage, owner, "other_ds").await;
                let (chunk, tea) = (Uuid::new_v4(), Uuid::new_v4());
                add_graph_node(&*s.graph, chunk, "DocumentChunk").await;
                add_graph_node(&*s.graph, tea, "Entity").await;
                // The chunk is named by the kept item, so only `tea` sweeps.
                seed_provenance_nodes(
                    &s.db,
                    swept_dataset,
                    keep_data,
                    owner,
                    &[chunk],
                    "DocumentChunk",
                    serde_json::json!([]),
                )
                .await;
                s.graph
                    .add_edge(
                        &chunk.to_string(),
                        &tea.to_string(),
                        "contains",
                        edge_text("Alice likes tea."),
                    )
                    .await
                    .unwrap();
                let (claim_dataset, claim_data) = if claim_in_same_dataset {
                    (swept_dataset, keep_data)
                } else {
                    (other_dataset, other_data)
                };
                let (src, dst) = (Uuid::new_v4(), Uuid::new_v4());
                let mut row =
                    tenant_row(None, owner, claim_dataset, claim_data, (src, "likes", dst));
                row.attributes = Some(serde_json::json!({ "edge_text": "Alice likes tea." }));
                ops::graph_storage::upsert_edges(&s.db, &[row])
                    .await
                    .unwrap();
                let point = seed_edge_type_points(&s.vector, &["Alice likes tea."]).await[0];

                let result = svc
                    .execute(&DeleteRequest {
                        scope: DeleteScope::DataInDataset {
                            dataset_id: swept_dataset,
                            data_id: swept_data,
                            delete_dataset_if_empty: false,
                        },
                        mode: DeleteMode::Hard,
                        memory_only: false,
                    })
                    .await
                    .unwrap();

                assert!(!s.graph.has_node(&tea.to_string()).await.unwrap());
                assert!(s.graph.has_node(&chunk.to_string()).await.unwrap());
                assert_eq!(
                    edge_type_point_exists(&s.vector, point).await,
                    claim_in_same_dataset,
                    "{backend:?}, same dataset: {claim_in_same_dataset}"
                );
                assert_eq!(
                    result.deleted_orphan_edge_types,
                    usize::from(!claim_in_same_dataset),
                    "{backend:?}, same dataset: {claim_in_same_dataset}"
                );
            }
        }
    }

    /// A store whose `EdgeType` existence probes (`retrieve` on
    /// `EdgeType_relationship_name`) are counted and, with `fail`, fail;
    /// everything else, other collections' probes included, is the wrapped
    /// mock's.
    pub(crate) struct EdgeTypeProbes {
        pub(crate) inner: Arc<MockVectorDB>,
        pub(crate) fail: bool,
        /// `has_collection` on `EdgeType_relationship_name` fails too.
        pub(crate) fail_collection_check: bool,
        pub(crate) probes: std::sync::atomic::AtomicUsize,
    }

    impl EdgeTypeProbes {
        /// Every `EdgeType` probe fails.
        pub(crate) fn failing(inner: Arc<MockVectorDB>) -> Self {
            Self {
                inner,
                fail: true,
                fail_collection_check: false,
                probes: Default::default(),
            }
        }

        /// Every `EdgeType` probe is counted and answered.
        pub(crate) fn counting(inner: Arc<MockVectorDB>) -> Self {
            Self {
                inner,
                fail: false,
                fail_collection_check: false,
                probes: Default::default(),
            }
        }

        /// Asking whether the `EdgeType` collection exists fails.
        pub(crate) fn unchecked(inner: Arc<MockVectorDB>) -> Self {
            Self {
                inner,
                fail: false,
                fail_collection_check: true,
                probes: Default::default(),
            }
        }
    }

    #[async_trait::async_trait]
    impl VectorDB for EdgeTypeProbes {
        async fn create_collection(
            &self,
            data_type: &str,
            field_name: &str,
            dimension: usize,
        ) -> cognee_vector::VectorDBResult<()> {
            self.inner
                .create_collection(data_type, field_name, dimension)
                .await
        }
        async fn has_collection(
            &self,
            data_type: &str,
            field_name: &str,
        ) -> cognee_vector::VectorDBResult<bool> {
            if self.fail_collection_check
                && data_type == EDGE_TYPE_DATA_TYPE
                && field_name == EDGE_TYPE_FIELD
            {
                return Err(cognee_vector::VectorDBError::StorageError(
                    "injected has_collection failure".to_string(),
                ));
            }
            self.inner.has_collection(data_type, field_name).await
        }
        async fn index_points(
            &self,
            data_type: &str,
            field_name: &str,
            points: &[cognee_vector::VectorPoint],
        ) -> cognee_vector::VectorDBResult<()> {
            self.inner.index_points(data_type, field_name, points).await
        }
        async fn search_similar(
            &self,
            data_type: &str,
            field_name: &str,
            query: &[f32],
            limit: usize,
        ) -> cognee_vector::VectorDBResult<Vec<cognee_vector::SearchResult>> {
            self.inner
                .search_similar(data_type, field_name, query, limit)
                .await
        }
        async fn delete_collection(
            &self,
            data_type: &str,
            field_name: &str,
        ) -> cognee_vector::VectorDBResult<()> {
            self.inner.delete_collection(data_type, field_name).await
        }
        async fn delete_points(
            &self,
            data_type: &str,
            field_name: &str,
            point_ids: &[Uuid],
        ) -> cognee_vector::VectorDBResult<()> {
            self.inner
                .delete_points(data_type, field_name, point_ids)
                .await
        }
        async fn retrieve(
            &self,
            data_type: &str,
            field_name: &str,
            ids: &[Uuid],
        ) -> cognee_vector::VectorDBResult<Vec<cognee_vector::SearchResult>> {
            if data_type == EDGE_TYPE_DATA_TYPE && field_name == EDGE_TYPE_FIELD {
                self.probes
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if self.fail {
                    return Err(cognee_vector::VectorDBError::StorageError(
                        "injected retrieve failure".to_string(),
                    ));
                }
            }
            self.inner.retrieve(data_type, field_name, ids).await
        }
        async fn collection_size(
            &self,
            data_type: &str,
            field_name: &str,
        ) -> cognee_vector::VectorDBResult<usize> {
            self.inner.collection_size(data_type, field_name).await
        }
    }

    /// One dataset, `x_ds`, of one document whose ledger row and graph edge
    /// `alice -uses-> sqlite` carry the text "Alice uses SQLite.". Returns the
    /// owner and alice's id. Seeds no `EdgeType` point.
    async fn seed_alice_uses_sqlite(s: &CascadeStore) -> (Uuid, Uuid) {
        let owner = Uuid::new_v4();
        let (dataset_id, data_id) = seed_dataset_with_data(&s.db, &s.storage, owner, "x_ds").await;
        let (alice, sqlite) = (Uuid::new_v4(), Uuid::new_v4());
        seed_provenance_nodes(
            &s.db,
            dataset_id,
            data_id,
            owner,
            &[alice, sqlite],
            "Entity",
            serde_json::json!([]),
        )
        .await;
        let mut row = tenant_row(None, owner, dataset_id, data_id, (alice, "uses", sqlite));
        row.attributes = Some(serde_json::json!({ "edge_text": "Alice uses SQLite." }));
        ops::graph_storage::upsert_edges(&s.db, &[row])
            .await
            .unwrap();
        add_graph_node(&*s.graph, alice, "Entity").await;
        add_graph_node(&*s.graph, sqlite, "Entity").await;
        s.graph
            .add_edge(
                &alice.to_string(),
                &sqlite.to_string(),
                "uses",
                edge_text("Alice uses SQLite."),
            )
            .await
            .unwrap();
        (owner, alice)
    }

    /// Without the legacy `EdgeType_relationship_name` collection a delete
    /// has no point to free and asks the graph nothing about them (SDK-2041,
    /// Python's `_cleanup_orphaned_edge_types` early return): no incident-edge
    /// read, no in-use lookup. The data itself still goes.
    #[tokio::test]
    async fn a_delete_without_the_edge_type_collection_asks_the_graph_nothing() {
        let s = CascadeStore::new(Backend::Mock).await;
        let (owner, alice) = seed_alice_uses_sqlite(&s).await;

        let result = s
            .svc
            .execute(&dataset_request(owner, "x_ds", DeleteMode::Soft))
            .await
            .unwrap();

        assert!(!s.graph.has_node(&alice.to_string()).await.unwrap());
        assert_eq!(result.deleted_vector_points, 0, "{result:?}");
        assert!(
            !result.warnings.iter().any(|w| w.contains("EdgeType")),
            "{:?}",
            result.warnings
        );
        let calls = s.mock.as_ref().expect("mock backend").get_call_log();
        assert!(
            !calls
                .iter()
                .any(|c| c == "get_incident_edges" || c == "find_edge_type_points_in_use"),
            "{calls:?}"
        );
    }

    /// A failed check for the `EdgeType` collection does not fail the delete
    /// (Python `5a9599d27`): the data goes, the point is kept, and a warning
    /// says so.
    #[tokio::test]
    async fn a_failed_edge_type_collection_check_keeps_the_point_and_warns() {
        let vector = Arc::new(MockVectorDB::new());
        let s = CascadeStore::with_vector(
            Backend::Mock,
            Some(Arc::new(EdgeTypeProbes::unchecked(vector.clone())) as Arc<dyn VectorDB>),
        )
        .await;
        let (owner, alice) = seed_alice_uses_sqlite(&s).await;
        let point = seed_edge_type_points(&vector, &["Alice uses SQLite."]).await[0];

        let result = s
            .svc
            .execute(&dataset_request(owner, "x_ds", DeleteMode::Soft))
            .await
            .unwrap();

        assert!(!s.graph.has_node(&alice.to_string()).await.unwrap());
        assert!(edge_type_point_exists(&vector, point).await);
        assert!(
            result
                .warnings
                .iter()
                .any(|w| w.contains("Failed to check for the EdgeType_relationship_name")),
            "{:?}",
            result.warnings
        );
    }

    /// A Soft dataset delete that frees a stored `EdgeType` point asks the
    /// vector store once whether it exists (SDK-2041): `points_no_edge_uses`
    /// probes it, and the vector cleanup deletes it on that answer instead of
    /// probing again. The point is deleted and counted all the same.
    #[tokio::test]
    async fn a_freed_edge_type_point_is_probed_once() {
        let vector = Arc::new(MockVectorDB::new());
        let probes = Arc::new(EdgeTypeProbes::counting(vector.clone()));
        let s = CascadeStore::with_vector(Backend::Mock, Some(probes.clone() as Arc<dyn VectorDB>))
            .await;
        let (owner, _) = seed_alice_uses_sqlite(&s).await;
        // The store the service uses, not `s.vector`.
        let point = seed_edge_type_points(&vector, &["Alice uses SQLite."]).await[0];

        let result = s
            .svc
            .execute(&dataset_request(owner, "x_ds", DeleteMode::Soft))
            .await
            .unwrap();

        assert!(!edge_type_point_exists(&vector, point).await);
        assert_eq!(result.deleted_vector_points, 1, "{result:?}");
        assert_eq!(
            probes.probes.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "one EdgeType existence probe per delete"
        );
    }

    /// When the `EdgeType` existence probe fails, the Hard sweep still
    /// deletes the point no edge uses, but it cannot know the point was ever
    /// stored: `deleted_orphan_edge_types` counts only points known to exist
    /// (here 0, whether or not the point was there), and warnings say why.
    #[tokio::test]
    async fn the_hard_sweep_counts_no_point_its_probe_could_not_see() {
        for stored in [false, true] {
            let vector = Arc::new(MockVectorDB::new());
            let s = CascadeStore::with_vector(
                Backend::Mock,
                Some(Arc::new(EdgeTypeProbes::failing(vector.clone())) as Arc<dyn VectorDB>),
            )
            .await;
            let (owner, _, tea, _) = seed_hard_sweep_case(&s, SweepKeeper::Nothing).await;
            // `seed_hard_sweep_case` seeded `s.vector`, which the service does
            // not use: seed the store it does, or leave it without the point.
            let point = EdgeType::deterministic_id("Alice likes tea.");
            vector
                .create_collection(EDGE_TYPE_DATA_TYPE, EDGE_TYPE_FIELD, 3)
                .await
                .unwrap();
            if stored {
                seed_edge_type_points(&vector, &["Alice likes tea."]).await;
            }

            let result = s
                .svc
                .execute(&dataset_request(owner, "gone_ds", DeleteMode::Hard))
                .await
                .unwrap();

            assert!(!s.graph.has_node(&tea.to_string()).await.unwrap());
            assert!(
                !edge_type_point_exists(&vector, point).await,
                "the point no edge uses is deleted all the same (stored: {stored})"
            );
            assert_eq!(result.deleted_orphan_edge_types, 0, "stored: {stored}");
            assert!(
                result
                    .warnings
                    .iter()
                    .any(|w| w.contains("injected retrieve failure")),
                "{:?}",
                result.warnings
            );
            assert!(
                result
                    .warnings
                    .iter()
                    .any(|w| w.contains("not counted in deleted_orphan_edge_types")),
                "{:?}",
                result.warnings
            );
        }
    }
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code — panics are acceptable failures"
)]
mod code_snapshot_tests {
    use std::sync::Arc;

    use cognee_code_graph::query::{
        CodeGraphSnapshot, SnapshotCacheKey, code_graph_snapshot_cache,
    };
    use cognee_graph::{GraphDBTrait, MockGraphDB};
    use uuid::Uuid;

    use super::{DeleteScope, invalidate_code_snapshots};

    async fn cached(dataset: Uuid, graph: &Arc<dyn GraphDBTrait>) -> SnapshotCacheKey {
        code_graph_snapshot_cache()
            .get_or_load(Some(dataset), graph, || async {
                Ok(CodeGraphSnapshot::empty())
            })
            .await
            .unwrap();
        SnapshotCacheKey::new(Some(dataset), graph)
    }

    /// Other tests of this binary delete concurrently and may clear the
    /// process-wide cache too, so only the invalidation itself is asserted.
    #[tokio::test]
    async fn deletes_invalidate_the_code_snapshots_they_may_have_changed() {
        let graph: Arc<dyn GraphDBTrait> = Arc::new(MockGraphDB::new());
        let dataset = Uuid::new_v4();
        let key = cached(dataset, &graph).await;
        invalidate_code_snapshots(&DeleteScope::DatasetById {
            dataset_id: dataset,
        });
        assert!(!code_graph_snapshot_cache().contains(&key));

        let key = cached(dataset, &graph).await;
        invalidate_code_snapshots(&DeleteScope::DataInDataset {
            dataset_id: dataset,
            data_id: Uuid::new_v4(),
            delete_dataset_if_empty: false,
        });
        assert!(!code_graph_snapshot_cache().contains(&key));

        // A by-name scope may reach any dataset: every snapshot goes.
        let key = cached(dataset, &graph).await;
        invalidate_code_snapshots(&DeleteScope::Dataset {
            owner_id: Uuid::new_v4(),
            dataset_name: "code".into(),
            tenant_id: None,
        });
        assert!(!code_graph_snapshot_cache().contains(&key));
    }
}
