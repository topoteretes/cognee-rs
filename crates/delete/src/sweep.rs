//! Rolling back one pipeline run's contribution to a dataset.
//!
//! The dataset-delete path answers "what does this dataset own"; this answers
//! "what did this run create", through the same artifact-deletion helpers. The
//! sweep is *told* a scope and executes it — every decision about which scope
//! to hand it belongs to run orchestration, not here.

use std::collections::BTreeSet;
use std::sync::Arc;

use cognee_database::{GraphEdge, RelationalDb, RunScope};
use cognee_graph::GraphDBTrait;
use cognee_vector::VectorDB;
use serde::{Deserialize, Serialize};
use tracing::{Span, error, instrument, warn};
use uuid::Uuid;

use crate::{DeleteError, delete_graph_artifacts, delete_vector_artifacts, edge_retrieval_text};

/// Which ownership rows a single sweep is responsible for.
///
/// Owned rather than borrowing, so a caller can compute a scope, log it, and
/// hand it on. [`RunScope`] is the borrowed shape the ledger queries take;
/// `as_run_scope` bridges the two without copying.
///
/// `pipeline_run_id` is the run *correlation* id
/// (`pipeline_runs.pipeline_run_id`), not a `pipeline_runs` row key — that
/// table holds one row per status transition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SweepScope {
    pub pipeline_run_id: Uuid,
    pub dataset_id: Uuid,
    /// `None` sweeps everything the run created in the dataset; `Some(ids)`
    /// narrows to those data items, and `Some(vec![])` sweeps nothing.
    pub data_ids: Option<Vec<Uuid>>,
}

impl SweepScope {
    /// Everything the run created in `dataset_id`.
    pub fn whole_run(pipeline_run_id: Uuid, dataset_id: Uuid) -> Self {
        Self {
            pipeline_run_id,
            dataset_id,
            data_ids: None,
        }
    }

    /// Only what the run created for `data_ids` in `dataset_id`. Artifacts a
    /// data item *outside* this list also produced are kept — that is what
    /// stops an item-scoped sweep deleting an entity a surviving file shares.
    ///
    /// The run's nil-`data_id` rows of an artifact (an EntityType's, a
    /// structural edge's, an ontology-first entity's delete guard, as cognify
    /// wrote them between SDK-1694 O5a and O6) are in the scope when every
    /// document row beside them is: a type only the swept items declared
    /// goes with them (O5b, see
    /// `cognee_database::ops::graph_storage::RunScope`).
    pub fn for_data(pipeline_run_id: Uuid, dataset_id: Uuid, data_ids: Vec<Uuid>) -> Self {
        Self {
            pipeline_run_id,
            dataset_id,
            data_ids: Some(data_ids),
        }
    }

    fn as_run_scope(&self) -> RunScope<'_> {
        RunScope {
            pipeline_run_id: self.pipeline_run_id,
            dataset_id: self.dataset_id,
            data_ids: self.data_ids.as_deref(),
        }
    }
}

/// The run id [`RunSweeper::sweep_run_keeping`] sets a run's kept rows aside
/// under while it sweeps the run: deterministic in the run, so a retry finds
/// rows a failed move-back left there.
pub fn holding_run_id(pipeline_run_id: Uuid) -> Uuid {
    Uuid::new_v5(&pipeline_run_id, b"cognee-rollback-kept-items")
}

/// What a sweep removed. Counts are per store, because a slug kept by an
/// outside claimant still loses its ownership row: `provenance_nodes_deleted`
/// is routinely larger than `graph_nodes_deleted`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SweepOutcome {
    pub graph_nodes_deleted: usize,
    /// Distinct graph edges `(source, target, relationship)` the sweep
    /// removed: those of the scope's rows no row outside it claims that leave
    /// the graph — with a deleted endpoint, or directly because the scope held
    /// their last per-document row. The run-sweep counterpart of
    /// [`DeleteResult::deleted_graph_edges`](crate::DeleteResult::deleted_graph_edges),
    /// narrower than it: the run's rows another scope still claims are not
    /// read, so an edge such a row names that cascades with a node the sweep
    /// deletes leaves the graph uncounted (a dataset delete counts its shared
    /// rows with a deleted endpoint too).
    #[serde(default)]
    pub graph_edges_deleted: usize,
    pub vector_points_deleted: usize,
    pub provenance_nodes_deleted: usize,
    pub provenance_edges_deleted: usize,
    /// Data items whose cognify completion marker the sweep cleared. Counts
    /// the items it *asked* to clear and got an acknowledgement for: clearing
    /// an item that carried no marker is a no-op, and under the intended
    /// ordering — markers are written after the sweep decision — that is the
    /// common case. An item whose clear failed is reported in `warnings`
    /// instead of counted here.
    pub data_items_unmarked: usize,
    /// What went wrong: a failed phase, an artifact that could not be
    /// removed, a marker that could not be cleared. Startup recovery leaves a
    /// run whose sweep reports any of these `STARTED`, for a later retry.
    pub warnings: Vec<String>,
    /// What the sweep did right but an operator should know about: the edges
    /// of rows written under a tenant other than the dataset's, which it
    /// leaves in the graph ([`crate::foreign_tenant_edges_warning`],
    /// SDK-1565 S4). Not a failure: retrying would change nothing, so
    /// recovery closes the run as usual.
    #[serde(default)]
    pub notices: Vec<String>,
}

/// Removes one pipeline run's contribution to one dataset.
///
/// The graph and vector stores are **required**, not optional. A sweep that
/// cannot reach them cannot restore the no-orphan-artifacts invariant, and
/// deleting the ownership rows regardless would manufacture exactly the orphan
/// this machinery exists to remove. Refusing to construct is the honest
/// failure; every real caller has both stores.
///
/// Takes the backend-neutral [`RelationalDb`] trait object rather than the
/// crate's narrower [`DeleteDb`](crate::DeleteDb) abstraction: the run-scoped
/// ledger queries a sweep needs live on
/// [`ProvenanceDb`](cognee_database::ProvenanceDb), not on `DeleteDb`, and
/// `RelationalDb` carries both for any relational backend. The ledger code here
/// is exercised against real in-memory SQLite rather than a mock.
pub struct RunSweeper {
    database: Arc<dyn RelationalDb>,
    graph_db: Arc<dyn GraphDBTrait>,
    vector_db: Arc<dyn VectorDB>,
}

impl RunSweeper {
    pub fn new(
        database: Arc<dyn RelationalDb>,
        graph_db: Arc<dyn GraphDBTrait>,
        vector_db: Arc<dyn VectorDB>,
    ) -> Self {
        Self {
            database,
            graph_db,
            vector_db,
        }
    }

    /// Remove the run's artifacts, ownership rows and completion markers
    /// within `scope`.
    ///
    /// Idempotent: a second sweep of the same scope selects nothing, deletes
    /// nothing and returns a zeroed [`SweepOutcome`].
    ///
    /// The order — artifacts, then ownership rows, then markers — is the whole
    /// point. If artifact deletion fails partway this returns `Err` with the
    /// ownership rows untouched, so they survive as the record of what still
    /// needs sweeping and re-running converges. The reverse order loses that.
    /// Marker clearing is the one phase a re-run *cannot* redo — the rows that
    /// name the items are gone by then — so it is best-effort: every item is
    /// attempted and the failures are reported together.
    ///
    /// **Residual.** Artifacts are deleted only when the ledger shows nothing
    /// outside the scope claims them, under both identities an edge has (its
    /// slug and its `EdgeType` retrieval text, derived per row from the
    /// `edge_text` attribute and the relationship name — see
    /// `graph_storage::get_edge_retrieval_texts_claimed_outside_run`. An edge
    /// whose endpoints survive leaves the graph when the scope held its last
    /// per-document row (SDK-1694 O6); one only a legacy or Python-shaped row
    /// names stays, with its vectors.
    #[instrument(
        name = "cognee.rollback.sweep",
        level = "info",
        skip_all,
        fields(
            cognee.rollback.pipeline_run_id = %scope.pipeline_run_id,
            cognee.rollback.dataset_id = %scope.dataset_id,
            cognee.rollback.data_item_count = tracing::field::Empty,
        ),
        err,
    )]
    pub async fn sweep(&self, scope: &SweepScope) -> Result<SweepOutcome, DeleteError> {
        let mut outcome = SweepOutcome::default();
        self.run(scope, &mut outcome).await?;
        Ok(outcome)
    }

    /// [`RunSweeper::sweep`], but reporting its own failure instead of
    /// returning it.
    ///
    /// The sweep runs on an error path. Its failure must never replace the
    /// pipeline error that triggered it, so it is logged and folded into
    /// [`SweepOutcome::warnings`] and whatever the sweep did manage is
    /// returned.
    pub async fn sweep_logging_failure(&self, scope: &SweepScope) -> SweepOutcome {
        let mut outcome = SweepOutcome::default();
        if let Err(e) = self.run(scope, &mut outcome).await {
            error!(
                pipeline_run_id = %scope.pipeline_run_id,
                dataset_id = %scope.dataset_id,
                "Run sweep failed; the store may still hold this run's artifacts: {e}"
            );
            outcome.warnings.push(format!("Run sweep failed: {e}"));
        }
        outcome
    }

    /// Remove everything run `pipeline_run_id` wrote in `dataset_id` **except
    /// what the data items in `keep` own** (Python's rollback:
    /// `Node.data_id.notin_(kept)`), and clear the markers of every other item
    /// it touched (SDK-1694 O5b).
    ///
    /// A kept item keeps its rows, its artifacts (and every artifact it shares
    /// with a swept item) and its completion marker. A nil-`data_id` row of
    /// the run stays while a kept item, or a row outside the run, still
    /// produces the artifact; one nothing else stands beside — a DLT schema
    /// node, a type only swept items declared — goes.
    ///
    /// Done without binding the swept or the kept items into the sweep's
    /// queries, so neither set is bounded by the backends' bound-variable
    /// caps: the kept rows (and the nil rows they guard) are moved to a
    /// holding run id, the run is swept whole — the moved rows are claimants
    /// outside it — and they are moved back. A failure of the move-back is
    /// reported; the kept rows then stay under the holding id
    /// ([`holding_run_id`]), still owned by their items, which no sweep of
    /// the run selects. With `keep` empty this is
    /// [`SweepScope::whole_run`].
    pub async fn sweep_run_keeping(
        &self,
        pipeline_run_id: Uuid,
        dataset_id: Uuid,
        keep: &[Uuid],
    ) -> Result<SweepOutcome, DeleteError> {
        let scope = SweepScope::whole_run(pipeline_run_id, dataset_id);
        let mut outcome = SweepOutcome::default();
        if keep.is_empty() {
            self.run(&scope, &mut outcome).await?;
            return Ok(outcome);
        }
        // The set-aside, the sweep and the move-back under one exclusive hold
        // of the store lock, as [`Self::run`] takes it for a plain sweep
        // (SDK-1567): the claimant check runs inside, and so do the retags
        // whose rows it reads as claimants.
        let keeping = cognee_models::dataset_scope::with_dataset(dataset_id, async {
            let holding = holding_run_id(pipeline_run_id);
            let db = &*self.database;
            let moved = async {
                cognee_database::ProvenanceDb::retag_run_rows(
                    db,
                    pipeline_run_id,
                    dataset_id,
                    Some(keep),
                    holding,
                )
                .await?;
                cognee_database::ProvenanceDb::retag_guarded_nil_rows(
                    db,
                    pipeline_run_id,
                    dataset_id,
                    holding,
                )
                .await
            }
            .await
            .map_err(|e| {
                DeleteError::Runtime(format!(
                    "Failed to set the kept items' rows of run {pipeline_run_id} aside: {e}"
                ))
            });
            let swept = match moved {
                Ok(_) => self.run_in_scope(&scope, &mut outcome).await,
                Err(e) => Err(e),
            };
            // Always move back whatever was moved, even after a failed sweep.
            let restored = cognee_database::ProvenanceDb::retag_run_rows(
                db,
                holding,
                dataset_id,
                None,
                pipeline_run_id,
            )
            .await
            .map_err(|e| {
                DeleteError::Runtime(format!(
                    "Failed to move the kept items' rows back to run {pipeline_run_id} (they \
                     stay under {holding}): {e}"
                ))
            });
            swept?;
            restored?;
            Ok(outcome)
        });
        cognee_core::store_lock::exclusive(keeping).await
    }

    /// [`RunSweeper::sweep_run_keeping`], reporting its own failure instead of
    /// returning it (see [`RunSweeper::sweep_logging_failure`]).
    pub async fn sweep_run_keeping_logging_failure(
        &self,
        pipeline_run_id: Uuid,
        dataset_id: Uuid,
        keep: &[Uuid],
    ) -> SweepOutcome {
        match self
            .sweep_run_keeping(pipeline_run_id, dataset_id, keep)
            .await
        {
            Ok(outcome) => outcome,
            Err(e) => {
                error!(
                    pipeline_run_id = %pipeline_run_id,
                    dataset_id = %dataset_id,
                    "Run sweep failed; the store may still hold this run's artifacts: {e}"
                );
                SweepOutcome {
                    warnings: vec![format!("Run sweep failed: {e}")],
                    ..SweepOutcome::default()
                }
            }
        }
    }

    /// The sweep, in the run's dataset scope: under per-dataset storage the
    /// run's artifacts live in that dataset's own databases.
    ///
    /// Under the exclusive side of the [store lock](cognee_core::store_lock),
    /// from the claimant check through the last graph and vector delete, so a
    /// cognify of another dataset cannot claim an artifact between the check
    /// that found it unclaimed and its removal (SDK-1567). The sweeper cannot
    /// tell a shared store from per-dataset storage, so it always takes it;
    /// under per-dataset storage that only holds other datasets' writes off for
    /// the sweep's duration. Taken inside the failed run's dataset lock, the
    /// order every destructive phase uses.
    async fn run(&self, scope: &SweepScope, outcome: &mut SweepOutcome) -> Result<(), DeleteError> {
        cognee_core::store_lock::exclusive(cognee_models::dataset_scope::with_dataset(
            scope.dataset_id,
            self.run_in_scope(scope, outcome),
        ))
        .await
    }

    async fn run_in_scope(
        &self,
        scope: &SweepScope,
        outcome: &mut SweepOutcome,
    ) -> Result<(), DeleteError> {
        let run_scope = scope.as_run_scope();
        let run_id = scope.pipeline_run_id;

        // 1. The data items to unmark, read *before* step 4 deletes the rows
        //    that carry the answer. Derived from the ledger alone, never from
        //    the caller's narrowing list: an item this run wrote no row for was
        //    not rolled back here, and any marker it carries was written by an
        //    earlier run that did complete it — which the contract keeps.
        let affected =
            cognee_database::ProvenanceDb::get_data_ids_for_run(&*self.database, &run_scope)
                .await
                .map_err(|e| {
                    DeleteError::Runtime(format!(
                        "Failed to get provenance data ids for run {run_id}: {e}"
                    ))
                })?;
        Span::current().record("cognee.rollback.data_item_count", affected.len() as i64);

        // 2. The rows whose slug no row outside the scope claims — another
        //    run, a pre-ownership NULL-run row, another dataset, or a data
        //    item this sweep is keeping. Only those artifacts may go.
        let nodes =
            cognee_database::ProvenanceDb::get_unique_nodes_for_run(&*self.database, &run_scope)
                .await
                .map_err(|e| {
                    DeleteError::Runtime(format!(
                        "Failed to get exclusively-owned provenance nodes for run {run_id}: {e}"
                    ))
                })?;
        let edges =
            cognee_database::ProvenanceDb::get_unique_edges_for_run(&*self.database, &run_scope)
                .await
                .map_err(|e| {
                    DeleteError::Runtime(format!(
                        "Failed to get exclusively-owned provenance edges for run {run_id}: {e}"
                    ))
                })?;

        // 2b. The same question for the edges' *other* identity. An
        //     `EdgeType_relationship_name` point is keyed on the edge's
        //     retrieval text, which is many-to-one over edges — a failed file's
        //     `is_a` edge and a surviving file's `is_a` edge resolve to one
        //     point — so slug exclusivity does not license deleting it. Only
        //     the texts no surviving row claims may go.
        //     Only the edges that leave the graph free their texts: those with
        //     an endpoint the sweep deletes, and those whose last per-document
        //     row the sweep takes, removed below (SDK-1694 O6 review). An edge
        //     that stays keeps its point.
        //     The dataset's tenant is a candidate for the rows' ids
        //     (`ledger_tenants`). A failed lookup fails the sweep, as every
        //     other ledger read of this phase does: nothing has been removed
        //     yet, so the run's rows stay for a retry, where falling back to
        //     no tenant would leave a tenant dataset's edges behind silently
        //     (SDK-1565 S4). A dataset that is gone has no tenant to try.
        let dataset =
            cognee_database::DeleteDb::get_dataset_by_id(&*self.database, scope.dataset_id)
                .await
                .map_err(|e| {
                    DeleteError::Runtime(format!(
                        "Failed to read dataset {} for its ledger tenant: {e}",
                        scope.dataset_id
                    ))
                })?;
        let tenants = crate::ledger_tenants(dataset.iter());
        outcome.notices.extend(crate::foreign_tenant_edges_warning(
            &edges, &nodes, &tenants,
        ));
        let edges = crate::removed_edges(&edges, &nodes, &tenants);
        // Every edge incident to a node the sweep deletes leaves the graph
        // with it, named by a row or not (SDK-709, SDK-1879): its text is
        // read while it is still there, and weighed with the rows' texts.
        // Only a store that still holds the legacy collection has points to
        // free (SDK-2041).
        let (edge_types_stored, stored_warning) =
            crate::edge_type_points::edge_type_points_stored(Some(&self.vector_db)).await;
        outcome.warnings.extend(stored_warning);
        let (edge_type_ids, edge_texts) = if edge_types_stored {
            let (cascaded, cascade_warning) = crate::edge_type_points::incident_edge_texts(
                Some(&self.graph_db),
                &crate::graph_node_ids(&nodes),
            )
            .await;
            outcome.warnings.extend(cascade_warning);
            self.deletable_edge_type_ids(&run_scope, &edges, &cascaded)
                .await?
        } else {
            Default::default()
        };

        // 3. Artifacts first: the nodes, then the edges no document holds any
        //    more whose endpoints both stay (`delete_unowned_edges`, as
        //    Python's graph-provenance delete removes every edge whose last
        //    source ref goes). Every other edge cascades with an endpoint.
        let (graph_nodes, graph_warnings) =
            delete_graph_artifacts(Some(&self.graph_db), &nodes).await?;
        outcome.graph_nodes_deleted = graph_nodes;
        outcome.warnings.extend(graph_warnings);
        outcome
            .warnings
            .extend(crate::delete_unowned_edges(Some(&self.graph_db), &edges, &nodes).await?);
        outcome.graph_edges_deleted = crate::graph_edge_count(&edges);

        // Of the unclaimed points, those no edge left in the graph uses.
        let unused = crate::edge_type_points::points_no_edge_uses(
            Some(&self.graph_db),
            Some(&self.vector_db),
            &edge_texts,
            edge_type_ids,
        )
        .await;
        outcome.warnings.extend(unused.warnings);

        let (vector_points, vector_warnings) = delete_vector_artifacts(
            Some(&self.vector_db),
            &nodes,
            &edges,
            &unused.ids,
            unused.known_to_exist,
        )
        .await?;
        outcome.vector_points_deleted = vector_points;
        outcome.warnings.extend(vector_warnings);

        // 4. Ownership rows second — *all* of the selection, not just the
        //    exclusive subset: the row records that this run wrote the
        //    artifact, which stays true whether or not the artifact survived.
        outcome.provenance_edges_deleted =
            cognee_database::ProvenanceDb::delete_edges_for_run(&*self.database, &run_scope)
                .await
                .map_err(|e| {
                    DeleteError::Runtime(format!(
                        "Failed to delete provenance edges for run {run_id}: {e}"
                    ))
                })? as usize;
        outcome.provenance_nodes_deleted =
            cognee_database::ProvenanceDb::delete_nodes_for_run(&*self.database, &run_scope)
                .await
                .map_err(|e| {
                    DeleteError::Runtime(format!(
                        "Failed to delete provenance nodes for run {run_id}: {e}"
                    ))
                })? as usize;

        // 5. Completion markers last, for every item the run touched —
        //    exclusive or not. An item whose every artifact is shared still had
        //    its work rolled back, so it must not look complete afterwards.
        //
        //    Best-effort, unlike every phase above it: the ownership rows are
        //    already gone, so a re-run reads an empty `affected` and nothing
        //    will ever clear what this loop skips. Stopping at the first
        //    failure would strand every later item marked complete with its
        //    artifacts deleted — precisely the all-or-nothing violation the
        //    sweep exists to repair, and one that incremental loading then
        //    skips forever. So each item is attempted, and the failures are
        //    raised together at the end.
        let mut failures = 0usize;
        for data_id in &affected {
            match cognee_database::DeleteDb::clear_cognify_pipeline_status_for_data(
                &*self.database,
                *data_id,
                scope.dataset_id,
            )
            .await
            {
                Ok(()) => outcome.data_items_unmarked += 1,
                Err(e) => {
                    failures += 1;
                    let message = format!(
                        "Failed to clear the cognify completion marker for data {data_id}: {e}"
                    );
                    warn!("{message}");
                    outcome.warnings.push(message);
                }
            }
        }
        if failures > 0 {
            return Err(DeleteError::Runtime(format!(
                "Failed to clear {failures} of {} cognify completion markers for run {run_id}; \
                 those data items are still marked complete but their artifacts are gone",
                affected.len()
            )));
        }

        Ok(())
    }

    /// The `EdgeType` point ids `edges` and the incident edges of the deleted
    /// nodes (`cascaded`, their texts) may take with them: those no surviving
    /// row claims a text of, compared on point ids. Returned with the
    /// candidate texts, for the graph half of the check
    /// ([`crate::edge_type_points::points_no_edge_uses`]).
    ///
    /// The claimant query is skipped when there is nothing to filter: it is
    /// a scan, and for an empty scope it would honestly answer "everything is
    /// claimed".
    async fn deletable_edge_type_ids(
        &self,
        run_scope: &RunScope<'_>,
        edges: &[GraphEdge],
        cascaded: &[String],
    ) -> Result<(BTreeSet<Uuid>, Vec<String>), DeleteError> {
        if edges.is_empty() && cascaded.is_empty() {
            return Ok((BTreeSet::new(), Vec::new()));
        }

        let claimed: Vec<String> =
            cognee_database::ProvenanceDb::get_edge_retrieval_texts_claimed_outside_run(
                &*self.database,
                run_scope,
            )
            .await
            .map_err(|e| {
                DeleteError::Runtime(format!(
                    "Failed to get the edge retrieval texts claimed outside run {}: {e}",
                    run_scope.pipeline_run_id
                ))
            })?;

        // A row that records no text weighs the text its graph edge carries
        // too (see `graph_retrieval_texts`); the edges are still in the graph.
        let graph_texts = crate::graph_retrieval_texts(Some(&self.graph_db), edges).await;
        let candidates: Vec<String> = edges
            .iter()
            .map(edge_retrieval_text)
            .filter(|text| !text.is_empty())
            .chain(graph_texts)
            .chain(cascaded.iter().cloned())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        Ok((
            crate::edge_type_points::unclaimed_points(&candidates, claimed),
            candidates,
        ))
    }
}
