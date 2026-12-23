#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code — panics are acceptable failures"
)]
//! SDK-1567: in a shared store, a delete's (or a run sweep's) claimant check
//! and its graph/vector delete are atomic with respect to a cognify of
//! another dataset.
//!
//! Each case pauses the destructive phase right after its claimant check —
//! [`MockGraphDB::pause_next_delete_nodes`] holds its first `delete_nodes`
//! call — runs a cognify of dataset B that claims the same entities, then
//! lets the phase go on. Before the store lock, B's cognify wrote its ledger
//! rows and nodes inside that window and the phase then deleted the nodes,
//! leaving B's rows naming nodes the graph no longer had. Now B's write unit
//! waits for the phase, writes after it, and its nodes survive.
//!
//! Its own test binary: the store lock is process-wide, and these cases hold
//! its exclusive side across a pause, which would stall every write unit of
//! the tests sharing the `it` process, and they read the lock's waiter count,
//! which other tests' writers would inflate. Within the binary the cases run
//! one at a time ([`SERIAL`]) for the same reason.
//!
//! Offline: a scripted LLM, mock embeddings, the mock graph and vector stores,
//! in-memory SQLite.

mod token_graph_llm;

use std::sync::Arc;
use std::time::Duration;

use cognee_cognify::{CognifyConfig, cognify};
use cognee_core::{DatasetLocks, store_lock};
use cognee_database::ops::data::create_data;
use cognee_database::ops::datasets::{attach_data_to_dataset, create_dataset};
use cognee_database::ops::graph_storage::get_nodes_by_dataset;
use cognee_database::{
    DatabaseConnection, DeleteDb, PipelineRunRepository, RelationalDb, SeaOrmPipelineRunRepository,
    connect, initialize,
};
use cognee_delete::{
    DeleteMode, DeleteRequest, DeleteScope, DeleteService, RunSweeper, SweepScope,
};
use cognee_embedding::MockEmbeddingEngine;
use cognee_graph::GraphDBTrait;
use cognee_models::{Data, Dataset, Entity};
use cognee_ontology::NoOpOntologyResolver;
use cognee_storage::{MockStorage, StorageTrait};
use cognee_test_utils::{MockGraphDB, MockVectorDB};
use cognee_vector::VectorDB;
use token_graph_llm::TypesLlm;
use uuid::Uuid;

/// Held for each case's whole length: one case's paused exclusive phase would
/// hold another's setup cognify off, and that writer would then count as this
/// case's writer reaching its unit.
static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Both datasets' documents name the same two entities.
const TEXT: &str = "Alice:Person Acme:Company Alice~works_at~Acme";

/// One store that every dataset shares, as in a single-user deployment.
#[derive(Clone)]
struct Store {
    db: Arc<DatabaseConnection>,
    storage: Arc<dyn StorageTrait>,
    graph: Arc<MockGraphDB>,
    vector_db: Arc<MockVectorDB>,
    owner_id: Uuid,
}

/// A dataset and its one data item.
#[derive(Clone, Copy)]
struct Ds {
    id: Uuid,
    data_id: Uuid,
}

impl Store {
    async fn new() -> Self {
        let conn = connect("sqlite::memory:").await.expect("connect sqlite");
        initialize(&conn).await.expect("initialize");
        let graph = Arc::new(MockGraphDB::new());
        graph.initialize().await.expect("initialize the graph");
        Self {
            db: Arc::new(conn),
            storage: Arc::new(MockStorage::new()),
            graph,
            vector_db: Arc::new(MockVectorDB::new()),
            owner_id: Uuid::new_v4(),
        }
    }

    fn graph_db(&self) -> Arc<dyn GraphDBTrait> {
        Arc::clone(&self.graph) as Arc<dyn GraphDBTrait>
    }

    /// Create dataset `name` with one document of `text`, not yet cognified.
    async fn dataset(&self, name: &str, text: &str) -> (Ds, Data) {
        let id = Uuid::new_v4();
        create_dataset(&self.db, Dataset::new(name.into(), self.owner_id, None, id))
            .await
            .expect("create the dataset");
        let data = self.document(id, name, text).await;
        (
            Ds {
                id,
                data_id: data.id,
            },
            data,
        )
    }

    /// Add a document of `text` to dataset `dataset_id`.
    async fn document(&self, dataset_id: Uuid, name: &str, text: &str) -> Data {
        let data_id = Uuid::new_v4();
        let location = self
            .storage
            .store(text.as_bytes(), &format!("{name}-{data_id}"))
            .await
            .expect("store the file");
        let data = Data::builder(
            data_id,
            format!("{name}.txt"),
            location,
            format!("{name}.txt"),
            "txt",
            "text/plain",
            format!("hash-{data_id}"),
            self.owner_id,
        )
        .build();
        create_data(&self.db, data.clone())
            .await
            .expect("persist the Data row");
        attach_data_to_dataset(&self.db, dataset_id, data_id)
            .await
            .expect("attach to the dataset");
        data
    }

    async fn cognify(&self, dataset_id: Uuid, data: Data) {
        self.cognify_all(dataset_id, vec![data]).await;
    }

    /// Cognify `data` of dataset `dataset_id` in one run.
    async fn cognify_all(&self, dataset_id: Uuid, data: Vec<Data>) {
        let config = CognifyConfig::default()
            .with_chunk_size(1500)
            .with_max_parallel_extractions(1)
            .with_summarization(false);
        let repo: Arc<dyn PipelineRunRepository> =
            Arc::new(SeaOrmPipelineRunRepository::new(Arc::clone(&self.db)));
        let pool: Arc<dyn cognee_core::CpuPool> = Arc::new(
            cognee_core::RayonThreadPool::with_default_threads().expect("RayonThreadPool"),
        );
        cognify(
            data,
            dataset_id,
            Some(self.owner_id),
            None,
            None,
            Arc::new(TypesLlm),
            Arc::clone(&self.storage),
            self.graph_db(),
            Arc::clone(&self.vector_db) as Arc<dyn VectorDB>,
            Arc::new(MockEmbeddingEngine::new(8)),
            self.db.clone(),
            repo,
            pool,
            Arc::new(NoOpOntologyResolver::new()),
            &config,
        )
        .await
        .expect("cognify succeeds");
    }

    /// A cognified dataset of one document of [`TEXT`].
    async fn cognified(&self, name: &str) -> Ds {
        let (ds, data) = self.dataset(name, TEXT).await;
        self.cognify(ds.id, data).await;
        ds
    }

    /// The delete service, wired as the hosts wire it: shared store, the
    /// process-wide dataset locks.
    fn deletes(&self) -> DeleteService {
        DeleteService::new(
            Arc::clone(&self.storage),
            self.db.clone() as Arc<dyn DeleteDb>,
        )
        .with_graph_db(self.graph_db())
        .with_vector_db(Arc::clone(&self.vector_db) as Arc<dyn VectorDB>)
        .with_dataset_locks(DatasetLocks::global())
    }

    async fn delete(&self, scope: DeleteScope) {
        self.delete_in(scope, DeleteMode::Soft).await;
    }

    async fn delete_in(&self, scope: DeleteScope, mode: DeleteMode) {
        let request = DeleteRequest {
            scope,
            mode,
            memory_only: false,
        };
        self.deletes()
            .execute(&request)
            .await
            .expect("delete succeeds");
    }

    /// The run that wrote dataset `ds`'s row for Alice: the run whose sweep
    /// would remove her.
    async fn run_of(&self, ds: Ds) -> Uuid {
        let alice = Entity::id_for("Alice");
        get_nodes_by_dataset(&self.db, ds.id)
            .await
            .expect("read the ledger")
            .into_iter()
            .find(|row| row.slug == alice)
            .and_then(|row| row.pipeline_run_id)
            .expect("Alice's row carries its run's id")
    }

    fn has_vector(&self, id: Uuid) -> bool {
        self.vector_db
            .all_points()
            .values()
            .flatten()
            .any(|point| point.id == id)
    }

    /// Dataset `ds` claims both entities, and every node its ledger names is
    /// in the graph, with the entities' vectors in the vector store.
    async fn assert_intact(&self, ds: Ds, case: &str) {
        let rows = get_nodes_by_dataset(&self.db, ds.id)
            .await
            .expect("read the ledger");
        for name in ["Alice", "Acme"] {
            let id = Entity::id_for(name);
            assert!(
                rows.iter().any(|row| row.slug == id),
                "{case}: B's ledger claims {name}"
            );
            assert!(
                self.has_vector(id),
                "{case}: {name}'s vector was deleted after B claimed it"
            );
        }
        for row in &rows {
            assert!(
                self.graph
                    .has_node(&row.slug.to_string())
                    .await
                    .expect("has_node"),
                "{case}: B's ledger names {} ({}), which the graph no longer holds",
                row.slug,
                row.node_type
            );
        }
    }
}

/// Run `destructive` until it reaches the `delete_nodes` call `pause` holds
/// (right after its claimant check), cognify `b` into that window, then let
/// the phase finish, and check B's artifacts.
///
/// The cognify is given until it either finishes (the race, unfixed) or waits
/// on the store lock (the fix) before the phase is released, so the outcome
/// does not depend on timing.
async fn interleave<F>(
    store: &Store,
    pause: Arc<cognee_graph::DeleteNodesPause>,
    destructive: F,
    case: &str,
) where
    F: std::future::Future<Output = ()> + Send + 'static,
{
    let phase = tokio::spawn(destructive);
    tokio::time::timeout(Duration::from_secs(60), pause.entered())
        .await
        .unwrap_or_else(|_| panic!("{case}: the destructive phase never reached its delete"));

    let (b, data) = store.dataset("b", TEXT).await;
    let writer = {
        let store = store.clone();
        tokio::spawn(async move { store.cognify(b.id, data).await })
    };
    let held_off = async {
        while !writer.is_finished() && store_lock::shared_waiters() == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(60), held_off)
        .await
        .unwrap_or_else(|_| panic!("{case}: B's cognify neither finished nor waited"));
    let finished_inside_the_window = writer.is_finished();

    pause.release();
    phase.await.expect("the destructive phase");
    writer.await.expect("B's cognify");

    // The loss first: without the lock, this is what fails.
    store.assert_intact(b, case).await;
    assert!(
        !finished_inside_the_window,
        "{case}: B's cognify wrote while the destructive phase held the store"
    );
}

/// Scenario: dataset A's delete has found Alice and Acme unclaimed when B's
/// cognify claims them.
/// Expected: B's write waits for the delete, and B's entities survive it.
/// Verification: B's ledger rows, graph nodes and vectors after both finish.
#[tokio::test]
async fn a_dataset_delete_does_not_remove_what_a_concurrent_cognify_claims() {
    let _serial = SERIAL.lock().await;
    let store = Store::new().await;
    let a = store.cognified("a").await;
    let deleting = store.clone();
    interleave(
        &store,
        store.graph.pause_next_delete_nodes(),
        async move {
            deleting
                .delete(DeleteScope::DatasetById { dataset_id: a.id })
                .await;
        },
        "dataset delete",
    )
    .await;
}

/// Scenario: the same race on the data-item delete path.
/// Expected and verification: as for the dataset delete.
#[tokio::test]
async fn a_data_delete_does_not_remove_what_a_concurrent_cognify_claims() {
    let _serial = SERIAL.lock().await;
    let store = Store::new().await;
    let a = store.cognified("a").await;
    let deleting = store.clone();
    interleave(
        &store,
        store.graph.pause_next_delete_nodes(),
        async move {
            deleting
                .delete(DeleteScope::DataInDataset {
                    dataset_id: a.id,
                    data_id: a.data_id,
                    delete_dataset_if_empty: false,
                })
                .await;
        },
        "data delete",
    )
    .await;
}

/// Scenario: the same race on a failed run's sweep — A's run is swept whole,
/// as its rollback would, while B's cognify claims its entities.
/// Expected and verification: as for the deletes.
#[tokio::test]
async fn a_run_sweep_does_not_remove_what_a_concurrent_cognify_claims() {
    let _serial = SERIAL.lock().await;
    let store = Store::new().await;
    let a = store.cognified("a").await;
    let run = store.run_of(a).await;
    let sweeper = RunSweeper::new(
        store.db.clone() as Arc<dyn RelationalDb>,
        store.graph_db(),
        Arc::clone(&store.vector_db) as Arc<dyn VectorDB>,
    );
    interleave(
        &store,
        store.graph.pause_next_delete_nodes(),
        async move {
            sweeper
                .sweep(&SweepScope::whole_run(run, a.id))
                .await
                .expect("the sweep succeeds");
        },
        "run sweep",
    )
    .await;
}

/// Scenario: cognifies and deletes on one shared store at once — of other
/// datasets, and of the same dataset (a new document cognified while another
/// of its items is deleted) — through the process-wide dataset locks.
/// Expected: no deadlock between the dataset locks and the store lock; every
/// operation completes.
/// Verification: everything finishes within the timeout, and the datasets
/// left in the store are intact.
#[tokio::test]
async fn concurrent_deletes_and_cognifies_do_not_deadlock() {
    let _serial = SERIAL.lock().await;
    let store = Store::new().await;
    let doomed = store.cognified("doomed").await;
    let trimmed = store.cognified("trimmed").await;
    let shared = store.cognified("shared").await;
    let (fresh, fresh_data) = store.dataset("fresh", TEXT).await;
    let added = store.document(shared.id, "shared-2", TEXT).await;

    let work = async {
        tokio::join!(
            store.delete(DeleteScope::DatasetById {
                dataset_id: doomed.id
            }),
            store.delete(DeleteScope::DataInDataset {
                dataset_id: trimmed.id,
                data_id: trimmed.data_id,
                delete_dataset_if_empty: false,
            }),
            store.delete(DeleteScope::DataInDataset {
                dataset_id: shared.id,
                data_id: shared.data_id,
                delete_dataset_if_empty: false,
            }),
            store.cognify(fresh.id, fresh_data),
            store.cognify(shared.id, added),
        )
    };
    tokio::time::timeout(Duration::from_secs(120), work)
        .await
        .expect("concurrent deletes and cognifies deadlocked");

    store.assert_intact(fresh, "fresh dataset").await;
    store.assert_intact(shared, "same-dataset cognify").await;
}

/// Scenario: a failed run that keeps its completed documents
/// (`sweep_run_keeping`, the rollback's `WholeRunKeeping` decision and startup
/// recovery's path) sweeps the rest while B's cognify claims its entities.
/// Expected and verification: as for the plain sweep — the set-aside, the
/// sweep and the move-back hold the store lock together.
#[tokio::test]
async fn a_run_sweep_keeping_items_does_not_remove_what_a_concurrent_cognify_claims() {
    let _serial = SERIAL.lock().await;
    let store = Store::new().await;
    let (a, swept) = store.dataset("a", TEXT).await;
    let kept = store.document(a.id, "a-kept", "Zed:Person").await;
    let kept_id = kept.id;
    store.cognify_all(a.id, vec![swept, kept]).await;
    let run = store.run_of(a).await;
    let sweeper = RunSweeper::new(
        store.db.clone() as Arc<dyn RelationalDb>,
        store.graph_db(),
        Arc::clone(&store.vector_db) as Arc<dyn VectorDB>,
    );
    interleave(
        &store,
        store.graph.pause_next_delete_nodes(),
        async move {
            sweeper
                .sweep_run_keeping(run, a.id, &[kept_id])
                .await
                .expect("the sweep succeeds");
        },
        "run sweep keeping items",
    )
    .await;
    assert!(
        store
            .graph
            .has_node(&Entity::id_for("Zed").to_string())
            .await
            .expect("has_node"),
        "the kept document's entity stays"
    );
}

/// Scenario: a hard delete's orphan sweep in a shared store finds Alice — a
/// degree-one Entity no ledger row names (an import, a legacy graph) —
/// unclaimed, and B's cognify claims her before the sweep deletes her.
/// Expected: B's write waits for the sweep; Alice survives with B's claim.
/// Verification: B's ledger rows, graph nodes and vectors after both finish.
#[tokio::test]
async fn a_hard_delete_orphan_sweep_does_not_remove_what_a_concurrent_cognify_claims() {
    let _serial = SERIAL.lock().await;
    let store = Store::new().await;
    let alice = Entity::id_for("Alice").to_string();
    store
        .graph
        .add_node_raw(serde_json::json!({"id": alice, "type": "Entity", "name": "Alice"}))
        .await
        .expect("seed the orphan");
    store
        .graph
        .add_node_raw(serde_json::json!({"id": "neighbour", "type": "Untracked"}))
        .await
        .expect("seed its neighbour");
    store
        .graph
        .add_edge(&alice, "neighbour", "mentions", None)
        .await
        .expect("give it degree one");
    let other = store
        .dataset("other", "Zed:Person Yan:Person Zed~knows~Yan")
        .await;
    store.cognify(other.0.id, other.1).await;

    let deleting = store.clone();
    interleave(
        &store,
        store.graph.pause_delete_nodes_of(&alice),
        async move {
            deleting
                .delete_in(
                    DeleteScope::DatasetById {
                        dataset_id: other.0.id,
                    },
                    DeleteMode::Hard,
                )
                .await;
        },
        "hard-delete orphan sweep",
    )
    .await;
}
