//! SDK-1705 P3: rolling back a failed code-graph load removes exactly what
//! that run wrote, and never what an earlier run of the same repository
//! wrote. The code-graph ledger records only what a run writes (Python's
//! `add_data_points` over `to_write`, and the new typed edges after their
//! write), and an upsert keeps the run that created a row, so the run's rows
//! are its own nodes and edges.
//!
//! A shell script stands in for enola (the code-graph crate's
//! `tests/fixtures/bin/enola`); the graph is the mock, the ledger real
//! in-memory SQLite.
#![cfg(unix)]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code — panics are acceptable failures"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use cognee_code_graph::{CodeGraphConfig, CodeGraphLedger, CodeGraphOwner, load_code_graph};
use cognee_database::{DatabaseConnection, connect, initialize, ops};
use cognee_delete::{RunSweeper, SweepScope};
use cognee_graph::{GraphDBTrait, MockGraphDB};
use cognee_models::{Data, Dataset};
use cognee_vector::{MockVectorDB, VectorDB};
use uuid::Uuid;

fn config() -> CodeGraphConfig {
    let enola =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../code-graph/tests/fixtures/bin/enola");
    CodeGraphConfig {
        enola_path: enola.to_string_lossy().into_owned(),
        ..CodeGraphConfig::default()
    }
}

/// A repository directory whose fake enola run copies `snapshot`.
fn repo(root: &Path, snapshot: &str) -> PathBuf {
    let repo = root.join("shop");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::write(repo.join(".fake-enola"), format!("snapshot:{snapshot}")).unwrap();
    let _ = std::fs::remove_dir_all(repo.join(".enola"));
    repo
}

type Shape = (BTreeSet<String>, BTreeSet<(String, String, String)>);

async fn graph_shape(graph: &MockGraphDB) -> Shape {
    let (nodes, edges) = graph.get_graph_data().await.unwrap();
    (
        nodes.into_iter().map(|(id, _)| id).collect(),
        edges
            .into_iter()
            .map(|(source, target, relationship, _)| (source, target, relationship))
            .collect(),
    )
}

/// Every ledger row of `owner`: `row id -> (slug, pipeline_run_id)`, nodes
/// and edges together.
async fn ledger_rows(
    db: &DatabaseConnection,
    owner: &CodeGraphOwner,
) -> BTreeMap<Uuid, (String, Option<Uuid>)> {
    let nodes = ops::graph_storage::get_nodes_by_data(db, owner.data_id, owner.dataset_id)
        .await
        .unwrap()
        .into_iter()
        .map(|row| (row.id, (row.slug.to_string(), row.pipeline_run_id)));
    let edges = ops::graph_storage::get_edges_by_data(db, owner.data_id, owner.dataset_id)
        .await
        .unwrap()
        .into_iter()
        .map(|row| (row.id, (row.slug.to_string(), row.pipeline_run_id)));
    nodes.chain(edges).collect()
}

/// A load that fails after its node and typed-edge writes (in the stale
/// sweep) leaves rows only for what it created; sweeping its run restores
/// the graph the earlier run left and keeps every row of that run.
#[tokio::test]
async fn a_failed_code_graph_run_rolls_back_only_what_it_wrote() {
    let db = connect("sqlite::memory:").await.unwrap();
    initialize(&db).await.unwrap();
    let db = Arc::new(db);
    let user_id = Uuid::new_v4();
    let dataset = Dataset::new("code".into(), user_id, None, Uuid::new_v4());
    let dataset_id = dataset.id;
    ops::datasets::create_dataset(&db, dataset).await.unwrap();
    let data_id = Uuid::new_v4();
    let data = Data::builder(
        data_id,
        "shop",
        "file:///tmp/shop/manifest.json",
        "file:///tmp/shop",
        "json",
        "application/json",
        format!("hash-{data_id}"),
        user_id,
    )
    .dataset_id(dataset_id)
    .build();
    ops::data::create_data(&db, data).await.unwrap();
    ops::datasets::attach_data_to_dataset(&db, dataset_id, data_id)
        .await
        .unwrap();
    let owner = |run| CodeGraphOwner {
        tenant_id: None,
        user_id,
        dataset_id,
        data_id,
        pipeline_run_id: Some(run),
    };
    let (earlier, failed) = (owner(Uuid::new_v4()), owner(Uuid::new_v4()));

    let root = tempfile::tempdir().unwrap();
    let graph = Arc::new(MockGraphDB::new());
    // basic_v2 first: loading basic over it adds a node, changes one, and
    // adds a typed edge.
    let repo_path = repo(root.path(), "basic_v2");
    load_code_graph(
        graph.as_ref(),
        Some(&CodeGraphLedger {
            db: db.as_ref(),
            owner: earlier,
        }),
        &config(),
        &repo_path,
        None,
        None,
    )
    .await
    .unwrap();
    let earlier_shape = graph_shape(&graph).await;
    let earlier_rows = ledger_rows(&db, &earlier).await;

    let repo_path = repo(root.path(), "basic");
    graph.set_delete_nodes_error("graph down");
    load_code_graph(
        graph.as_ref(),
        Some(&CodeGraphLedger {
            db: db.as_ref(),
            owner: failed,
        }),
        &config(),
        &repo_path,
        None,
        None,
    )
    .await
    .unwrap_err();
    graph.clear_delete_nodes_error();

    // The failed run wrote new nodes and a new typed edge, and recorded them
    // under its run; every row the earlier run created kept its run.
    let failed_shape = graph_shape(&graph).await;
    let new_nodes: BTreeSet<String> = failed_shape
        .0
        .difference(&earlier_shape.0)
        .cloned()
        .collect();
    let new_edges: BTreeSet<(String, String, String)> = failed_shape
        .1
        .difference(&earlier_shape.1)
        .cloned()
        .collect();
    assert!(!new_nodes.is_empty());
    assert!(
        new_edges.iter().any(|(_, _, relationship)| !matches!(
            relationship.as_str(),
            "part_of" | "belongs_to_set"
        )),
        "{new_edges:?}"
    );
    let rows = ledger_rows(&db, &earlier).await;
    for (id, row) in &earlier_rows {
        assert_eq!(rows.get(id), Some(row), "an earlier row changed");
    }
    let run_rows: BTreeSet<String> = rows
        .values()
        .filter(|(_, run)| *run == failed.pipeline_run_id)
        .map(|(slug, _)| slug.clone())
        .collect();
    let node_slugs: BTreeSet<String> = run_rows
        .iter()
        .filter(|slug| failed_shape.0.contains(*slug))
        .cloned()
        .collect();
    assert_eq!(
        node_slugs, new_nodes,
        "the run's node rows are its new nodes"
    );
    assert_eq!(
        run_rows.len() - node_slugs.len(),
        new_edges.len(),
        "the run's edge rows are its new edges"
    );

    let sweeper = RunSweeper::new(
        db.clone(),
        graph.clone() as Arc<dyn GraphDBTrait>,
        Arc::new(MockVectorDB::new()) as Arc<dyn VectorDB>,
    );
    sweeper
        .sweep(&SweepScope::whole_run(
            failed.pipeline_run_id.unwrap(),
            dataset_id,
        ))
        .await
        .unwrap();

    assert_eq!(graph_shape(&graph).await, earlier_shape);
    assert_eq!(ledger_rows(&db, &earlier).await, earlier_rows);
}
