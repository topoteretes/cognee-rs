#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code — panics are acceptable failures"
)]
//! SDK-1566: a binding `delete_data` call deletes soft unless `softDelete` is
//! explicitly `false`, pinned end to end through the shared op every binding
//! calls.
//!
//! The store is shared (access control off), so a stray `Stray -is_a-> thing`
//! pair no ledger row names — what old data, a failed delete or a write from
//! outside cognee leaves — sits beside the dataset. Both nodes are
//! degree-one: a soft delete keeps them and their vector points, as Python's
//! `datasets.delete_data` does; `{"softDelete": false}` runs Hard, whose
//! degree-one sweep removes them.
//!
//! No LLM is needed: data is added without cognify and embeddings use the mock
//! provider.
#![cfg(all(feature = "ladybug", feature = "lancedb"))]

use std::collections::HashMap;

use serde_json::{Value, json};
use tempfile::TempDir;

use cognee::config::Settings;
use cognee::models::{Entity, EntityType};
use cognee::vector::VectorPoint;
use cognee_bindings_common::HandleState;
use cognee_bindings_common::ops::{datasets, pipeline};

/// Hermetic settings: every store under a temp dir, a dummy LLM key, the mock
/// embedding provider and access control off (one shared graph and vector
/// store).
fn settings_under(dir: &TempDir) -> Settings {
    let root = dir.path();
    Settings {
        sections: [
            (
                "relational.url".to_string(),
                json!(format!(
                    "sqlite://{}?mode=rwc",
                    root.join("cognee.db").display()
                )),
            ),
            ("embedding.provider".to_string(), json!("mock")),
            ("llm.api_key".to_string(), json!("sk-test")),
        ]
        .into(),
        data_root_directory: root.join("data").to_string_lossy().into_owned(),
        system_root_directory: root.join("sys").to_string_lossy().into_owned(),
        enable_access_control: false,
        ..Settings::default()
    }
}

/// A handle with one added (not cognified) document and the stray pair
/// planted in its shared stores. Returns the handle and the
/// `(dataset_id, data_id)` of the document.
async fn handle_with_a_stray_pair(dir: &TempDir, dataset: &str) -> (HandleState, String, String) {
    let state = HandleState::from_settings(settings_under(dir));
    let added = pipeline::add(
        &state,
        json!({ "type": "text", "text": "Alice met Bob in Paris." }),
        dataset,
        &Value::Null,
    )
    .await
    .expect("add");
    let rows = added["added"].as_array().expect("added rows");
    assert_eq!(rows.len(), 1, "{added}");
    let data_id = rows[0]["id"].as_str().expect("data id").to_owned();
    let dataset_id = datasets::list_datasets(&state).await.expect("datasets")[0]["id"]
        .as_str()
        .expect("dataset id")
        .to_owned();

    let svc = state.services().await.expect("services");
    for (id, node_type, name) in [
        (stray(), "Entity", "Stray"),
        (thing(), "EntityType", "thing"),
    ] {
        svc.graph_db
            .add_node_raw(json!({"id": id.to_string(), "type": node_type, "name": name}))
            .await
            .unwrap();
        let vector = svc.embedding_engine.embed(&[name]).await.unwrap().remove(0);
        let point = VectorPoint {
            id,
            vector,
            metadata: HashMap::from([("text".to_string(), json!(name))]),
        };
        svc.vector_db
            .upsert_raw_vectors(node_type, "name", &[point])
            .await
            .unwrap();
    }
    svc.graph_db
        .add_edge(&stray().to_string(), &thing().to_string(), "is_a", None)
        .await
        .unwrap();
    drop(svc);
    assert!(has_node(&state, stray()).await);
    assert!(has_point(&state, "Entity", stray()).await);
    (state, dataset_id, data_id)
}

fn stray() -> uuid::Uuid {
    Entity::id_for("Stray")
}

fn thing() -> uuid::Uuid {
    EntityType::id_for("thing")
}

async fn has_node(state: &HandleState, id: uuid::Uuid) -> bool {
    let svc = state.services().await.expect("services");
    svc.graph_db.has_node(&id.to_string()).await.unwrap()
}

async fn has_point(state: &HandleState, node_type: &str, id: uuid::Uuid) -> bool {
    let svc = state.services().await.expect("services");
    !svc.vector_db
        .retrieve(node_type, "name", &[id])
        .await
        .unwrap()
        .is_empty()
}

#[tokio::test(flavor = "multi_thread")]
async fn delete_data_without_options_is_soft_and_keeps_an_unledgered_degree_one_node() {
    let dir = TempDir::new().expect("tempdir");
    let (state, dataset_id, data_id) = handle_with_a_stray_pair(&dir, "sdk1566-soft").await;

    let result = datasets::delete_data(&state, &dataset_id, &data_id, &json!({}))
        .await
        .expect("delete_data");
    assert_eq!(result["deleted_orphan_entities"], 0, "{result}");

    assert!(
        datasets::list_data(&state, &dataset_id)
            .await
            .expect("list data")
            .as_array()
            .expect("rows")
            .is_empty(),
        "the document is deleted"
    );
    for (id, node_type) in [(stray(), "Entity"), (thing(), "EntityType")] {
        assert!(
            has_node(&state, id).await,
            "a soft delete keeps the unledgered degree-one {node_type}"
        );
        assert!(
            has_point(&state, node_type, id).await,
            "and its {node_type} point"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn delete_data_with_soft_delete_false_is_hard_and_sweeps_it() {
    let dir = TempDir::new().expect("tempdir");
    let (state, dataset_id, data_id) = handle_with_a_stray_pair(&dir, "sdk1566-hard").await;

    datasets::delete_data(
        &state,
        &dataset_id,
        &data_id,
        &json!({ "softDelete": false }),
    )
    .await
    .expect("delete_data");

    assert!(
        !has_node(&state, stray()).await,
        "a hard delete sweeps the unledgered degree-one node"
    );
    assert!(
        !has_point(&state, "Entity", stray()).await,
        "with its vector point"
    );
}
