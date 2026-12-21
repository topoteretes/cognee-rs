//! `reembed_dataset` on a real dataset: the `dataset_database` row,
//! per-dataset storage and a LanceDB store per dataset, with deterministic
//! stand-ins for the embedding models. Port of Python's
//! `test_reembed_dataset.py`.
//!
//! A deployment's embedding model is fixed per [`ComponentManager`], so a
//! model change is a second manager on the same system directory (a restart
//! with another `EMBEDDING_MODEL`), as in production.
//!
//! Not ported: the dataset routing cases (Rust has no routing rows,
//! SDK-2144), the engine-bound-model race (a Rust vector engine does not
//! embed), and the adapter that cannot list (every per-dataset store lists).

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use cognee_components::{
    DatasetReembedIncomplete, EMBEDDING_DIMENSIONS_KEY, EMBEDDING_MODEL_KEY, EMBEDDING_REEMBED_KEY,
    STAGED_COLLECTIONS_KEY,
};
use cognee_embedding::{EmbeddingEngine, EmbeddingError, EmbeddingResult};
use cognee_models::Dataset;
use cognee_models::dataset_scope::with_dataset;
use cognee_vector::{VectorDB, VectorPoint};
use serde_json::{Value, json};
use uuid::Uuid;

use super::*;
use crate::config::{ConfigManager, Settings};

const CHUNKS: [&str; 3] = ["a", "bb", "ccc"];

/// The embedding engine of one model: a vector names its width on axis 0.
struct Model {
    name: &'static str,
    width: usize,
    fail_after: Option<usize>,
    embedded: Mutex<Vec<String>>,
}

impl Model {
    fn new(name: &'static str, width: usize) -> Self {
        Self {
            name,
            width,
            fail_after: None,
            embedded: Mutex::new(Vec::new()),
        }
    }

    fn vector(&self, text: &str) -> Vec<f32> {
        let mut values = vec![0.0; self.width];
        values[0] = self.width as f32;
        values[1 + text.len() % (self.width - 1)] = 1.0;
        values
    }

    fn embedded(&self) -> usize {
        self.embedded.lock().unwrap().len() // lock poison is unrecoverable
    }
}

#[async_trait]
impl EmbeddingEngine for Model {
    async fn embed(&self, texts: &[&str]) -> EmbeddingResult<Vec<Vec<f32>>> {
        let mut embedded = self.embedded.lock().unwrap(); // lock poison is unrecoverable
        if self.fail_after.is_some_and(|limit| embedded.len() >= limit) {
            return Err(EmbeddingError::ApiError(
                "embedding provider is down".to_string(),
            ));
        }
        embedded.extend(texts.iter().map(|t| t.to_string()));
        Ok(texts.iter().map(|t| self.vector(t)).collect())
    }
    fn dimension(&self) -> usize {
        self.width
    }
    fn batch_size(&self) -> usize {
        1
    }
    fn max_concurrent_batches(&self) -> usize {
        1
    }
    fn max_sequence_length(&self) -> usize {
        512
    }
}

/// A deployment embedding with `model`, on the system directory `root`.
fn deployment(root: &Path, model: &Model, access_control: bool) -> ComponentManager {
    let mut settings = Settings::default();
    settings.overlay_from(
        &cognee_config_core::MapEnv::new()
            .with(
                "ENABLE_BACKEND_ACCESS_CONTROL",
                if access_control { "true" } else { "false" },
            )
            .with("GRAPH_DATABASE_PROVIDER", "ladybug")
            .with("VECTOR_DB_PROVIDER", "lancedb")
            .with("EMBEDDING_PROVIDER", "mock")
            .with("EMBEDDING_MODEL", model.name)
            .with("EMBEDDING_DIMENSIONS", model.width.to_string())
            .with("COGNEE_SKIP_PREFLIGHT", "true"),
    );
    let cm = ComponentManager::new(ConfigManager::new(settings));
    cm.config()
        .set_system_root_directory(&root.to_string_lossy());
    cm.config()
        .set(
            "relational_db_url",
            json!(format!(
                "sqlite:{}?mode=rwc",
                root.join("cognee.db").display()
            )),
        )
        .unwrap();
    cm
}

/// A dataset built with `old`: three chunks. Returns its id and the ids of
/// the chunks by text.
async fn dataset_built_with(root: &Path, old: &Model) -> (Uuid, HashMap<String, Uuid>) {
    let cm = deployment(root, old, true);
    let dataset = Dataset::new("reembed".into(), Uuid::new_v4(), None, Uuid::new_v4());
    let id = dataset.id;
    let db = cm.database().await.unwrap();
    cognee_database::IngestDb::create_dataset(&*db, dataset)
        .await
        .unwrap();
    let vector = cm.vector_db().await.unwrap();
    let mut ids = HashMap::new();
    let points: Vec<VectorPoint> = CHUNKS
        .iter()
        .map(|text| {
            let point = VectorPoint::new(Uuid::new_v4(), old.vector(text))
                .with_metadata("text", json!(text))
                .with_metadata("type", json!("IndexSchema"));
            ids.insert(text.to_string(), point.id);
            point
        })
        .collect();
    with_dataset(id, async {
        vector
            .create_collection("_Chunk", "text", old.width)
            .await
            .unwrap();
        vector
            .index_points("_Chunk", "text", &points)
            .await
            .unwrap();
    })
    .await;
    drop(vector);
    cm.close().await;
    (id, ids)
}

/// The dataset's recorded vector connection info.
async fn record(cm: &ComponentManager, id: Uuid) -> Value {
    let db = cm.database().await.unwrap();
    db.get_dataset_database(id)
        .await
        .unwrap()
        .unwrap()
        .vector_database_connection_info
}

/// Re-embed with `model` standing in for the deployment's embedding engine.
async fn reembed_with(
    cm: &ComponentManager,
    model: &Model,
    id: Uuid,
    configure: impl FnOnce(Reembed<'_>) -> Reembed<'_>,
) -> Result<ReembeddedDataset, ReembedError> {
    let storage = cm.dataset_storage().await.unwrap().unwrap();
    DatasetLocks::global()
        .hold([id], configure(Reembed::new(&storage, model)).run(id))
        .await
}

/// Every chunk holds `model`'s vector, and the dataset reads and writes with it.
async fn assert_used_like_a_dataset_of(cm: &ComponentManager, model: &Model, id: Uuid) {
    let vector = cm.vector_db().await.unwrap();
    with_dataset(id, async {
        let ids = vector.list_point_ids("_Chunk", "text").await.unwrap();
        let rows = vector
            .retrieve_points("_Chunk", "text", &ids)
            .await
            .unwrap();
        assert_eq!(rows.len(), CHUNKS.len());
        for row in &rows {
            let text = row.metadata["text"].as_str().unwrap();
            assert_eq!(row.vector, model.vector(text), "{text}");
        }
        let found = vector
            .search_similar("_Chunk", "text", &model.vector("bb"), 1)
            .await
            .unwrap();
        assert_eq!(found[0].metadata["text"], json!("bb"));
        let added = VectorPoint::new(Uuid::new_v4(), model.vector("dddd"))
            .with_metadata("text", json!("dddd"));
        vector
            .index_points("_Chunk", "text", std::slice::from_ref(&added))
            .await
            .unwrap();
        vector
            .delete_points("_Chunk", "text", &[added.id])
            .await
            .unwrap();
        let staged: Vec<(String, String)> = vector
            .list_collections()
            .await
            .unwrap()
            .into_iter()
            .filter(|(d, f)| format!("{d}_{f}").starts_with(collections::STAGING_PREFIX))
            .collect();
        assert!(staged.is_empty(), "{staged:?}");
    })
    .await;
}

fn assert_refused_as_unfinished(error: &ComponentError, id: Uuid, model: &str) {
    match error {
        ComponentError::DatasetReembedIncomplete(DatasetReembedIncomplete {
            dataset_id,
            target_model,
        }) => {
            assert_eq!(*dataset_id, id);
            assert_eq!(target_model, model);
        }
        other => panic!("expected DatasetReembedIncomplete, got {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_dataset_is_rebuilt_and_recorded_with_the_new_model() {
    let root = tempfile::tempdir().unwrap();
    let (old, new) = (Model::new("old", 3), Model::new("new", 5));
    let (id, _) = dataset_built_with(root.path(), &old).await;
    let cm = deployment(root.path(), &new, true);
    assert_eq!(record(&cm, id).await[EMBEDDING_MODEL_KEY], json!("old"));
    // A dataset built with another width is refused, as before.
    let storage = cm.dataset_storage().await.unwrap().unwrap();
    assert!(storage.vector_for(id).await.is_err());

    let result = reembed_with(&cm, &new, id, |r| r).await.unwrap();

    assert_eq!(
        (result.embedding_model.as_str(), result.embedding_dimensions),
        ("new", 5)
    );
    assert_eq!(result.collections, ["_Chunk_text"]);
    assert_eq!(result.rows_embedded, CHUNKS.len());
    let recorded = record(&cm, id).await;
    assert_eq!(
        (
            &recorded[EMBEDDING_MODEL_KEY],
            &recorded[EMBEDDING_DIMENSIONS_KEY]
        ),
        (&json!("new"), &json!(5))
    );
    assert!(recorded.get(EMBEDDING_REEMBED_KEY).is_none());
    // The dataset is now used with the new model, like one built with it ...
    assert_used_like_a_dataset_of(&cm, &new, id).await;
    cm.close().await;
    // ... and refuses the old one, as any dataset refuses a model that did
    // not build it.
    let old_cm = deployment(root.path(), &old, true);
    let message = old_cm
        .dataset_storage()
        .await
        .unwrap()
        .unwrap()
        .vector_for(id)
        .await
        .err()
        .unwrap()
        .to_string();
    assert!(message.contains("new (5 dimensions)"), "{message}");
    old_cm.close().await;
}

/// Through the public function: the model is the deployment's own engine.
#[tokio::test(flavor = "multi_thread")]
async fn the_dataset_moves_to_the_deployment_model() {
    let root = tempfile::tempdir().unwrap();
    let (old, new) = (Model::new("old", 3), Model::new("new", 5));
    let (id, ids) = dataset_built_with(root.path(), &old).await;
    let cm = deployment(root.path(), &new, true);

    let result = reembed_dataset(&cm, id).await.unwrap();

    assert_eq!(
        (result.embedding_model.as_str(), result.embedding_dimensions),
        ("new", 5)
    );
    let engine = cm.embedding_engine().await.unwrap();
    let vector = cm.vector_db().await.unwrap();
    with_dataset(id, async {
        let rows = vector
            .retrieve_points("_Chunk", "text", &ids.values().copied().collect::<Vec<_>>())
            .await
            .unwrap();
        assert_eq!(rows.len(), CHUNKS.len());
        for row in rows {
            let text = row.metadata["text"].as_str().unwrap();
            let expected = engine.embed(&[text]).await.unwrap().remove(0);
            assert_eq!(row.vector, expected);
        }
    })
    .await;
    drop(vector);
    cm.close().await;
}

/// An engine an operation got before the call keeps working after it: the
/// call hands the engines it used back instead of closing them.
#[tokio::test(flavor = "multi_thread")]
async fn an_engine_held_through_the_call_still_works() {
    let root = tempfile::tempdir().unwrap();
    let (old, renamed) = (Model::new("old", 3), Model::new("renamed", 3));
    let (id, _) = dataset_built_with(root.path(), &old).await;
    let cm = deployment(root.path(), &renamed, true);
    let storage = cm.dataset_storage().await.unwrap().unwrap();
    // Same width: the dataset binds, and an operation holds its engine.
    let held = storage.vector_for(id).await.unwrap();

    reembed_with(&cm, &renamed, id, |r| r).await.unwrap();

    assert_eq!(held.collection_size("_Chunk", "text").await.unwrap(), 3);
    assert_eq!(record(&cm, id).await[EMBEDDING_MODEL_KEY], json!("renamed"));
    drop(held);
    cm.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_embedding_leaves_the_dataset_as_it_was() {
    let root = tempfile::tempdir().unwrap();
    let old = Model::new("old", 3);
    let failing = Model {
        fail_after: Some(2),
        ..Model::new("new", 5)
    };
    let (id, _) = dataset_built_with(root.path(), &old).await;
    let cm = deployment(root.path(), &failing, true);

    // One row per step, so the provider goes down with some rows staged.
    let error = reembed_with(&cm, &failing, id, |r| r.rows_per_step(1))
        .await
        .unwrap_err();
    assert!(matches!(error, ReembedError::Embedding(_)), "{error:?}");
    assert_eq!(failing.embedded(), 2);
    let recorded = record(&cm, id).await;
    assert_eq!(recorded[EMBEDDING_MODEL_KEY], json!("old"));
    assert_eq!(recorded[EMBEDDING_DIMENSIONS_KEY], json!(3));
    assert!(recorded.get(EMBEDDING_REEMBED_KEY).is_none());
    cm.close().await;
    // Nothing staged is left, and the dataset goes on with the old model.
    let old_cm = deployment(root.path(), &old, true);
    assert_used_like_a_dataset_of(&old_cm, &old, id).await;
    old_cm.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unfinished_reembed_blocks_the_dataset_until_it_is_run_again() {
    let root = tempfile::tempdir().unwrap();
    let (old, new, other) = (
        Model::new("old", 3),
        Model::new("new", 5),
        Model::new("other", 7),
    );
    let (id, _) = dataset_built_with(root.path(), &old).await;
    let cm = deployment(root.path(), &new, true);

    let error = reembed_with(&cm, &new, id, |mut r| {
        r.die_before_replace = true;
        r
    })
    .await
    .unwrap_err();
    assert!(error.to_string().contains("the process died"));

    let unfinished = record(&cm, id).await[EMBEDDING_REEMBED_KEY].clone();
    assert_eq!(unfinished[EMBEDDING_MODEL_KEY], json!("new"));
    assert_eq!(unfinished[STAGED_COLLECTIONS_KEY], json!(["_Chunk_text"]));
    // Neither model may use the dataset: its vectors are in two states.
    let storage = cm.dataset_storage().await.unwrap().unwrap();
    assert_refused_as_unfinished(&storage.vector_for(id).await.err().unwrap(), id, "new");
    cm.close().await;
    let old_cm = deployment(root.path(), &old, true);
    let old_storage = old_cm.dataset_storage().await.unwrap().unwrap();
    assert_refused_as_unfinished(&old_storage.graph_for(id).await.err().unwrap(), id, "new");
    old_cm.close().await;
    // A different model cannot take over what the first one staged.
    let other_cm = deployment(root.path(), &other, true);
    let error = reembed_with(&other_cm, &other, id, |r| r)
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("unfinished re-embed with 'new'"),
        "{error}"
    );
    assert_eq!(other.embedded(), 0);
    other_cm.close().await;

    let cm = deployment(root.path(), &new, true);
    let result = reembed_with(&cm, &new, id, |r| r).await.unwrap();

    // Everything was staged by the first call.
    assert_eq!(result.rows_embedded, 0);
    assert_eq!(result.collections, ["_Chunk_text"]);
    assert!(record(&cm, id).await.get(EMBEDDING_REEMBED_KEY).is_none());
    assert_used_like_a_dataset_of(&cm, &new, id).await;
    cm.close().await;
}

/// Its centroids are computed from vectors, and dropping them restarts their
/// epoch.
#[tokio::test(flavor = "multi_thread")]
async fn a_dataset_with_a_truth_subspace_is_refused_unchanged() {
    let root = tempfile::tempdir().unwrap();
    let (old, new) = (Model::new("old", 3), Model::new("new", 5));
    let (id, _) = dataset_built_with(root.path(), &old).await;
    let old_cm = deployment(root.path(), &old, true);
    let vector = old_cm.vector_db().await.unwrap();
    let centroid = Uuid::new_v4();
    let (centroid_type, centroid_field) = TRUTH_CENTROID_COLLECTION;
    with_dataset(id, async {
        vector
            .upsert_raw_vectors(
                centroid_type,
                centroid_field,
                &[VectorPoint::new(centroid, vec![0.0, 1.0, 0.0]).with_metadata("slot", json!(0))],
            )
            .await
            .unwrap();
    })
    .await;
    drop(vector);
    old_cm.close().await;

    let cm = deployment(root.path(), &new, true);
    let error = reembed_with(&cm, &new, id, |r| r).await.unwrap_err();
    assert!(
        error.to_string().contains("has a truth subspace"),
        "{error}"
    );
    assert_eq!(error.python_name(), "CogneeValidationError");
    assert!(record(&cm, id).await.get(EMBEDDING_REEMBED_KEY).is_none());
    assert_eq!(new.embedded(), 0);
    cm.close().await;

    // Without its rows the collection is only an old-width table: dropped,
    // not refused.
    let old_cm = deployment(root.path(), &old, true);
    let vector = old_cm.vector_db().await.unwrap();
    with_dataset(id, async {
        assert_eq!(
            vector
                .list_point_ids(centroid_type, centroid_field)
                .await
                .unwrap(),
            [centroid]
        );
        vector
            .delete_points(centroid_type, centroid_field, &[centroid])
            .await
            .unwrap();
    })
    .await;
    drop(vector);
    old_cm.close().await;

    let cm = deployment(root.path(), &new, true);
    reembed_with(&cm, &new, id, |r| r).await.unwrap();
    let vector = cm.vector_db().await.unwrap();
    with_dataset(id, async {
        assert!(
            !vector
                .has_collection(centroid_type, centroid_field)
                .await
                .unwrap()
        );
    })
    .await;
    drop(vector);
    assert_used_like_a_dataset_of(&cm, &new, id).await;
    cm.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn one_dataset_cannot_be_reembedded_when_datasets_share_a_store() {
    let root = tempfile::tempdir().unwrap();
    let cm = deployment(root.path(), &Model::new("new", 5), false);

    let error = reembed_dataset(&cm, Uuid::new_v4()).await.unwrap_err();

    assert!(matches!(error, ReembedError::AccessControlOff), "{error:?}");
    assert!(error.to_string().contains("backend access control off"));
    cm.close().await;
}

/// A dataset with no storage yet has nothing to re-embed, and is not
/// provisioned by the call.
#[tokio::test(flavor = "multi_thread")]
async fn a_dataset_without_storage_is_left_unprovisioned() {
    let root = tempfile::tempdir().unwrap();
    let new = Model::new("new", 5);
    let cm = deployment(root.path(), &new, true);
    let dataset = Dataset::new("unstored".into(), Uuid::new_v4(), None, Uuid::new_v4());
    let id = dataset.id;
    let db = cm.database().await.unwrap();
    cognee_database::IngestDb::create_dataset(&*db, dataset)
        .await
        .unwrap();

    let result = reembed_dataset(&cm, id).await.unwrap();

    assert!(result.collections.is_empty());
    assert_eq!(result.rows_embedded, 0);
    assert!(db.get_dataset_database(id).await.unwrap().is_none());
    let _: Arc<dyn VectorDB> = cm.vector_db().await.unwrap();
    cm.close().await;
}

/// An id that names no dataset is refused as Python refuses it on entering
/// the dataset's context (`DatasetNotFoundError`, 404), and nothing is
/// provisioned.
#[tokio::test(flavor = "multi_thread")]
async fn an_unknown_dataset_is_refused() {
    let root = tempfile::tempdir().unwrap();
    let cm = deployment(root.path(), &Model::new("new", 5), true);
    let id = Uuid::new_v4();

    let error = reembed_dataset(&cm, id).await.unwrap_err();

    assert!(
        matches!(error, ReembedError::DatasetNotFound { dataset_id } if dataset_id == id),
        "{error:?}"
    );
    assert_eq!(error.to_string(), format!("Dataset {id} does not exist."));
    assert_eq!(error.python_name(), "DatasetNotFoundError");
    assert_eq!(error.status_code(), 404);
    let db = cm.database().await.unwrap();
    assert!(db.get_dataset_database(id).await.unwrap().is_none());
    cm.close().await;
}
