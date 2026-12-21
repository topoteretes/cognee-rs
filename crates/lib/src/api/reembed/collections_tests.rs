//! Re-embedding a vector store's collections, on real LanceDB files and, with
//! `PGVECTOR_TEST_URL`, a live pgvector. Port of Python's
//! `test_reembed_collections.py` (whose second store, Turso, is a closed
//! adapter here and has no per-dataset storage).
//!
//! The store is first written with one embedding model's vectors, then
//! staged and replaced with an engine that embeds with another, of another
//! width. The engines are deterministic stand-ins, so a stored vector tells
//! which model computed it.

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use cognee_embedding::{EmbeddingEngine, EmbeddingError, EmbeddingResult};
use cognee_vector::{
    LanceDbAdapter, PgVectorAdapter, SearchResult, VectorDB, VectorDBError, VectorDBResult,
    VectorPoint,
};
use serde_json::{Value, json};
use uuid::Uuid;

use super::*;

const OLD_WIDTH: usize = 3;
const NEW_WIDTH: usize = 5;
/// Texts per provider request: smaller than a collection, so a write batch is
/// embedded in several requests.
const REQUEST_SIZE: usize = 2;

/// An embedding model: axis 0 says which model, the rest say which text.
struct Model {
    marker: f32,
    width: usize,
    fail_after: Option<usize>,
    embedded: Mutex<Vec<String>>,
}

impl Model {
    fn new(marker: f32, width: usize) -> Self {
        Self {
            marker,
            width,
            fail_after: None,
            embedded: Mutex::new(Vec::new()),
        }
    }

    fn failing_after(mut self, texts: usize) -> Self {
        self.fail_after = Some(texts);
        self
    }

    fn vector(&self, text: &str) -> Vec<f32> {
        let mut values = vec![0.0; self.width];
        values[0] = self.marker;
        values[1 + text.len() % (self.width - 1)] = 1.0;
        values
    }

    fn embedded(&self) -> Vec<String> {
        self.embedded.lock().unwrap().clone() // lock poison is unrecoverable
    }
}

#[async_trait]
impl EmbeddingEngine for Model {
    async fn embed(&self, texts: &[&str]) -> EmbeddingResult<Vec<Vec<f32>>> {
        assert!(
            texts.len() <= REQUEST_SIZE,
            "a request over the provider limit"
        );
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
        REQUEST_SIZE
    }
    fn max_concurrent_batches(&self) -> usize {
        1
    }
    fn max_sequence_length(&self) -> usize {
        512
    }
}

/// An index row as cognify writes one: `IndexSchema` with its `text`.
fn row(text: &str, sets: &[&str], old: &Model) -> VectorPoint {
    VectorPoint::new(Uuid::new_v4(), old.vector(text.trim()))
        .with_metadata("text", json!(text))
        .with_metadata("type", json!("IndexSchema"))
        .with_metadata("belongs_to_set", json!(sets))
}

struct OldStore {
    old: Model,
    chunks: Vec<VectorPoint>,
    entities: Vec<VectorPoint>,
}

/// A store as the old model built it: two collections with rows, one empty.
async fn write_old_store(store: &dyn VectorDB) -> OldStore {
    let old = Model::new(1.0, OLD_WIDTH);
    let chunks = vec![
        row("a", &["alpha"], &old),
        row("bb", &["alpha", "beta"], &old),
        row("ccc", &[], &old),
        row("dddd", &[], &old),
        row("eeeee", &["beta"], &old),
    ];
    let entities = vec![row("Acme Corp", &[], &old), row("Berlin", &[], &old)];
    store
        .create_collection("_Chunk", "text", OLD_WIDTH)
        .await
        .unwrap();
    store.index_points("_Chunk", "text", &chunks).await.unwrap();
    store
        .create_collection("_Entity", "name", OLD_WIDTH)
        .await
        .unwrap();
    store
        .index_points("_Entity", "name", &entities)
        .await
        .unwrap();
    store
        .create_collection("_Summary", "text", OLD_WIDTH)
        .await
        .unwrap();
    OldStore {
        old,
        chunks,
        entities,
    }
}

/// Every row of a collection by id, with its vector.
async fn rows(store: &dyn VectorDB, collection: &str) -> HashMap<Uuid, VectorPoint> {
    let (data_type, field_name) = split_collection_name(collection).unwrap();
    let ids = store.list_point_ids(data_type, field_name).await.unwrap();
    store
        .retrieve_points(data_type, field_name, &ids)
        .await
        .unwrap()
        .into_iter()
        .map(|point| (point.id, point))
        .collect()
}

async fn staged(store: &dyn VectorDB) -> Vec<String> {
    collection_names(store)
        .await
        .unwrap()
        .into_iter()
        .filter(|name| name.starts_with(STAGING_PREFIX))
        .collect()
}

fn assert_close(got: &[f32], want: &[f32]) {
    assert_eq!(got.len(), want.len(), "{got:?} vs {want:?}");
    for (g, w) in got.iter().zip(want) {
        assert!((g - w).abs() < 1e-5, "{got:?} vs {want:?}");
    }
}

/// Run `case` on a fresh LanceDB store and, with `PGVECTOR_TEST_URL`, on a
/// fresh pgvector database. The CI PgVector lane sets it and fails on the
/// skip line below (`scripts/ci/assert_pg_suite_ran.sh`), so the pgvector
/// half cannot silently stop running there.
async fn on_every_store<F, Fut>(case: F)
where
    F: Fn(Arc<dyn VectorDB>) -> Fut,
    Fut: Future<Output = ()>,
{
    let dir = tempfile::tempdir().unwrap();
    let lance = LanceDbAdapter::new(dir.path().join("lance")).await.unwrap();
    case(Arc::new(lance)).await;

    let Some(base_url) = cognee_test_utils::pgvector_test_url() else {
        eprintln!("PGVECTOR_TEST_URL not set — skipping the pgvector case");
        return;
    };
    let db = cognee_test_utils::create_temp_postgres_db(&base_url)
        .await
        .unwrap();
    let pg = PgVectorAdapter::new(db.url(), NEW_WIDTH).await.unwrap();
    let pg: Arc<dyn VectorDB> = Arc::new(pg);
    case(Arc::clone(&pg)).await;
    pg.close().await.unwrap();
    db.cleanup().await;
}

#[tokio::test]
async fn every_collection_is_rebuilt_with_the_new_model() {
    on_every_store(|store| async move {
        let store = store.as_ref();
        let built = write_old_store(store).await;
        let new = Model::new(2.0, NEW_WIDTH);
        let names = reembeddable_collection_names(store).await.unwrap();
        assert_eq!(names, ["_Chunk_text", "_Entity_name", "_Summary_text"]);
        let before = rows(store, "_Chunk_text").await;

        let embedded = stage_collections(store, &new, &names).await.unwrap();
        replace_collections(store, &new, &names).await.unwrap();

        assert_eq!(embedded, built.chunks.len() + built.entities.len());
        let mut texts = new.embedded();
        texts.sort();
        let mut expected: Vec<String> = built
            .chunks
            .iter()
            .chain(&built.entities)
            .map(|p| p.metadata["text"].as_str().unwrap().to_string())
            .collect();
        expected.sort();
        assert_eq!(texts, expected);
        // Same collections, nothing staged left behind.
        assert_eq!(reembeddable_collection_names(store).await.unwrap(), names);
        assert!(staged(store).await.is_empty());

        let after = rows(store, "_Chunk_text").await;
        assert_eq!(after.len(), built.chunks.len());
        for (id, point) in &after {
            // The vector is the new model's embedding of the row's own text ...
            assert_close(
                &point.vector,
                &new.vector(point.metadata["text"].as_str().unwrap()),
            );
            // ... and nothing else about the row changed.
            assert_eq!(point.metadata, before[id].metadata);
        }
        let entity_texts: Vec<Value> = rows(store, "_Entity_name")
            .await
            .into_values()
            .map(|p| p.metadata["text"].clone())
            .collect();
        assert_eq!(entity_texts.len(), 2);
        assert!(entity_texts.contains(&json!("Berlin")));

        // The store answers a search at the new model's width.
        let found = store
            .search_similar("_Chunk", "text", &new.vector("ccc"), 1)
            .await
            .unwrap();
        assert_eq!(
            new.vector(found[0].metadata["text"].as_str().unwrap()),
            new.vector("ccc")
        );
        // A new row lands next to the rebuilt ones, and in the collection that was empty.
        let late = VectorPoint::new(Uuid::new_v4(), new.vector("ffffff"))
            .with_metadata("text", json!("ffffff"));
        store
            .index_points("_Chunk", "text", std::slice::from_ref(&late))
            .await
            .unwrap();
        store
            .index_points("_Summary", "text", &[late])
            .await
            .unwrap();
        assert_eq!(
            store.collection_size("_Chunk", "text").await.unwrap(),
            built.chunks.len() + 1
        );
        assert_eq!(store.collection_size("_Summary", "text").await.unwrap(), 1);
    })
    .await;
}

#[tokio::test]
async fn a_failed_embedding_changes_no_collection_and_the_next_call_continues() {
    on_every_store(|store| async move {
        let store = store.as_ref();
        let built = write_old_store(store).await;
        let names = reembeddable_collection_names(store).await.unwrap();
        let failing = Model::new(2.0, NEW_WIDTH).failing_after(4);

        // Two rows per step: the provider fails with some of a collection staged.
        let error = stage_collections_in_steps(store, &failing, &names, 2)
            .await
            .unwrap_err();
        assert!(matches!(error, ReembedError::Embedding(_)), "{error:?}");

        // Every collection still holds the old model's vectors.
        for point in rows(store, "_Chunk_text").await.values() {
            assert_close(
                &point.vector,
                &built.old.vector(point.metadata["text"].as_str().unwrap()),
            );
        }
        let found = store
            .search_similar("_Chunk", "text", &built.old.vector("a"), 1)
            .await
            .unwrap();
        assert_eq!(found.len(), 1);

        // The next call embeds only what the failed one did not stage.
        let new = Model::new(2.0, NEW_WIDTH);
        let already_staged = rows(store, &staging_collection_name("_Chunk_text"))
            .await
            .len();
        assert!(0 < already_staged && already_staged < built.chunks.len());

        let embedded = stage_collections(store, &new, &names).await.unwrap();
        replace_collections(store, &new, &names).await.unwrap();

        assert_eq!(
            embedded,
            built.chunks.len() + built.entities.len() - already_staged
        );
        assert_eq!(new.embedded().len(), embedded);
        let after = rows(store, "_Chunk_text").await;
        assert_eq!(after.len(), built.chunks.len());
        for point in after.values() {
            assert_close(
                &point.vector,
                &new.vector(point.metadata["text"].as_str().unwrap()),
            );
        }
    })
    .await;
}

/// A store whose raw writes to one collection die after the first: a process
/// killed while it rewrote a collection.
struct DiesWhileRewriting {
    inner: Arc<dyn VectorDB>,
    collection: String,
    writes: Mutex<usize>,
    /// Keep only this many points of the first write.
    first_write_keeps: usize,
    /// On the `n`-th listing of `late_collection`'s ids, write `late_point`
    /// into it first: a row that arrives after the last look for unstaged rows.
    late: Mutex<Option<(String, usize, VectorPoint)>>,
}

impl DiesWhileRewriting {
    fn new(inner: Arc<dyn VectorDB>) -> Self {
        Self {
            inner,
            collection: String::new(),
            writes: Mutex::new(0),
            first_write_keeps: usize::MAX,
            late: Mutex::new(None),
        }
    }
}

#[async_trait]
impl VectorDB for DiesWhileRewriting {
    async fn create_collection(&self, d: &str, f: &str, dim: usize) -> VectorDBResult<()> {
        self.inner.create_collection(d, f, dim).await
    }
    async fn has_collection(&self, d: &str, f: &str) -> VectorDBResult<bool> {
        self.inner.has_collection(d, f).await
    }
    async fn index_points(&self, d: &str, f: &str, p: &[VectorPoint]) -> VectorDBResult<()> {
        self.inner.index_points(d, f, p).await
    }
    async fn search_similar(
        &self,
        d: &str,
        f: &str,
        q: &[f32],
        k: usize,
    ) -> VectorDBResult<Vec<SearchResult>> {
        self.inner.search_similar(d, f, q, k).await
    }
    async fn delete_collection(&self, d: &str, f: &str) -> VectorDBResult<()> {
        self.inner.delete_collection(d, f).await
    }
    async fn delete_points(&self, d: &str, f: &str, ids: &[Uuid]) -> VectorDBResult<()> {
        self.inner.delete_points(d, f, ids).await
    }
    async fn upsert_raw_vectors(
        &self,
        d: &str,
        f: &str,
        points: &[VectorPoint],
    ) -> VectorDBResult<()> {
        if format!("{d}_{f}") == self.collection {
            let writes = {
                let mut writes = self.writes.lock().unwrap(); // lock poison is unrecoverable
                *writes += 1;
                *writes
            };
            if writes > 1 {
                return Err(VectorDBError::StorageError("the process died".to_string()));
            }
            let kept = &points[..points.len().min(self.first_write_keeps)];
            return self.inner.upsert_raw_vectors(d, f, kept).await;
        }
        self.inner.upsert_raw_vectors(d, f, points).await
    }
    async fn retrieve(&self, d: &str, f: &str, ids: &[Uuid]) -> VectorDBResult<Vec<SearchResult>> {
        self.inner.retrieve(d, f, ids).await
    }
    async fn retrieve_points(
        &self,
        d: &str,
        f: &str,
        ids: &[Uuid],
    ) -> VectorDBResult<Vec<VectorPoint>> {
        self.inner.retrieve_points(d, f, ids).await
    }
    async fn list_point_ids(&self, d: &str, f: &str) -> VectorDBResult<Vec<Uuid>> {
        let arrived = {
            let mut late = self.late.lock().unwrap(); // lock poison is unrecoverable
            match late.as_mut() {
                Some((collection, remaining, _)) if *collection == format!("{d}_{f}") => {
                    *remaining -= 1;
                    if *remaining == 0 {
                        late.take().map(|(_, _, point)| point)
                    } else {
                        None
                    }
                }
                _ => None,
            }
        };
        if let Some(point) = arrived {
            self.inner.index_points(d, f, &[point]).await?;
        }
        self.inner.list_point_ids(d, f).await
    }
    async fn collection_size(&self, d: &str, f: &str) -> VectorDBResult<usize> {
        self.inner.collection_size(d, f).await
    }
    async fn list_collections(&self) -> VectorDBResult<Vec<(String, String)>> {
        self.inner.list_collections().await
    }
}

#[tokio::test]
async fn a_replace_that_stopped_is_finished_by_the_next_call() {
    on_every_store(|store| async move {
        let built = write_old_store(store.as_ref()).await;
        let new = Model::new(2.0, NEW_WIDTH);
        let names = reembeddable_collection_names(store.as_ref()).await.unwrap();
        stage_collections(store.as_ref(), &new, &names)
            .await
            .unwrap();

        // Stop inside the first collection: it is dropped and only partly
        // written again (three rows per step, two of the first kept).
        let dying = DiesWhileRewriting {
            collection: "_Chunk_text".to_string(),
            first_write_keeps: 2,
            ..DiesWhileRewriting::new(Arc::clone(&store))
        };
        let error = replace_collections_in_steps(&dying, &new, &names, 3)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("the process died"), "{error}");
        assert_eq!(rows(store.as_ref(), "_Chunk_text").await.len(), 2);

        replace_collections(store.as_ref(), &new, &names)
            .await
            .unwrap();

        let chunks = rows(store.as_ref(), "_Chunk_text").await;
        assert_eq!(chunks.len(), built.chunks.len());
        assert_eq!(
            rows(store.as_ref(), "_Entity_name").await.len(),
            built.entities.len()
        );
        assert!(staged(store.as_ref()).await.is_empty());
        // Embedded once.
        assert_eq!(
            new.embedded().len(),
            built.chunks.len() + built.entities.len()
        );
    })
    .await;
}

#[tokio::test]
async fn a_row_without_text_is_refused_and_staging_can_be_undone() {
    on_every_store(|store| async move {
        let store = store.as_ref();
        let built = write_old_store(store).await;
        // Named to be staged last: the collections before it are staged when it
        // is refused.
        let centroid = Uuid::new_v4();
        store
            .upsert_raw_vectors(
                "_Zentroid",
                "vector",
                &[VectorPoint::new(centroid, vec![0.0, 1.0, 0.0]).with_metadata("slot", json!(0))],
            )
            .await
            .unwrap();
        let names = reembeddable_collection_names(store).await.unwrap();
        assert_eq!(names.last().map(String::as_str), Some("_Zentroid_vector"));

        let error = stage_collections(store, &Model::new(2.0, NEW_WIDTH), &names)
            .await
            .unwrap_err();
        match &error {
            ReembedError::CollectionNotReembeddable {
                collection,
                data_point_id,
            } => {
                assert_eq!(collection, "_Zentroid_vector");
                assert_eq!(*data_point_id, centroid);
            }
            other => panic!("expected CollectionNotReembeddable, got {other:?}"),
        }
        assert!(error.to_string().contains("has no text"));
        assert_eq!(error.python_name(), "CollectionNotReembeddableError");
        // The collections before it.
        assert_eq!(staged(store).await.len(), 3);
        drop_staging_collections(store).await.unwrap();
        let mut left = collection_names(store).await.unwrap();
        left.sort();
        assert_eq!(left, names);
        assert_eq!(rows(store, "_Chunk_text").await.len(), built.chunks.len());
    })
    .await;
}

/// An index write embeds the trimmed text, whatever the store keeps of the
/// padding.
#[tokio::test]
async fn a_row_is_embedded_from_the_text_an_index_write_embeds() {
    on_every_store(|store| async move {
        let store = store.as_ref();
        let old = Model::new(1.0, OLD_WIDTH);
        let padded = row("  padded chunk \n", &[], &old);
        store
            .create_collection("_Chunk", "text", OLD_WIDTH)
            .await
            .unwrap();
        store
            .index_points("_Chunk", "text", std::slice::from_ref(&padded))
            .await
            .unwrap();
        let new = Model::new(2.0, NEW_WIDTH);
        let names = reembeddable_collection_names(store).await.unwrap();

        stage_collections(store, &new, &names).await.unwrap();
        replace_collections(store, &new, &names).await.unwrap();

        assert_eq!(new.embedded(), ["padded chunk"]);
        let after = rows(store, "_Chunk_text").await;
        assert_eq!(
            after[&padded.id].metadata["text"],
            json!("  padded chunk \n")
        );
        assert_close(&after[&padded.id].vector, &new.vector("padded chunk"));
    })
    .await;
}

/// A second stage call (an interrupted one, continued) leaves staging equal
/// to the rows.
#[tokio::test]
async fn staging_again_follows_what_changed_in_the_collection() {
    on_every_store(|store| async move {
        let store = store.as_ref();
        let built = write_old_store(store).await;
        let new = Model::new(2.0, NEW_WIDTH);
        let names = reembeddable_collection_names(store).await.unwrap();
        stage_collections(store, &new, &names).await.unwrap();
        let added = row("added between the calls", &[], &built.old);
        store
            .index_points("_Chunk", "text", std::slice::from_ref(&added))
            .await
            .unwrap();
        store
            .delete_points("_Chunk", "text", &[built.chunks[0].id])
            .await
            .unwrap();

        // Only the added row is embedded.
        assert_eq!(stage_collections(store, &new, &names).await.unwrap(), 1);
        replace_collections(store, &new, &names).await.unwrap();

        let mut ids: Vec<Uuid> = rows(store, "_Chunk_text").await.into_keys().collect();
        ids.sort();
        let mut expected: Vec<Uuid> = built.chunks[1..].iter().map(|p| p.id).collect();
        expected.push(added.id);
        expected.sort();
        assert_eq!(ids, expected);
    })
    .await;
}

#[tokio::test]
async fn a_row_written_after_staging_is_embedded_before_its_collection_is_replaced() {
    on_every_store(|store| async move {
        let store = store.as_ref();
        let built = write_old_store(store).await;
        let new = Model::new(2.0, NEW_WIDTH);
        let names = reembeddable_collection_names(store).await.unwrap();
        stage_collections(store, &new, &names).await.unwrap();
        let late = row("written late", &[], &built.old);
        store
            .index_points("_Chunk", "text", std::slice::from_ref(&late))
            .await
            .unwrap();

        // The late row is embedded now.
        assert_eq!(replace_collections(store, &new, &names).await.unwrap(), 1);

        let after = rows(store, "_Chunk_text").await;
        assert_eq!(after.len(), built.chunks.len() + 1);
        assert_close(&after[&late.id].vector, &new.vector("written late"));
    })
    .await;
}

/// Should a row still be unstaged when its collection is about to go, nothing
/// is dropped.
#[tokio::test]
async fn a_collection_is_not_dropped_while_its_staging_lacks_a_row() {
    on_every_store(|store| async move {
        let built = write_old_store(store.as_ref()).await;
        let new = Model::new(2.0, NEW_WIDTH);
        let names = reembeddable_collection_names(store.as_ref())
            .await
            .unwrap();
        stage_collections(store.as_ref(), &new, &names)
            .await
            .unwrap();
        // The row arrives after the last look for unstaged rows: on the
        // second listing of the collection's ids in the replace.
        let late = row("written late", &[], &built.old);
        let racing = DiesWhileRewriting::new(Arc::clone(&store));
        *racing.late.lock().unwrap() = Some(("_Chunk_text".to_string(), 2, late.clone()));

        let error = replace_collections(&racing, &new, &names)
            .await
            .unwrap_err();
        assert!(
            matches!(&error, ReembedError::CollectionInUse { collection, rows: 1 } if collection == "_Chunk_text"),
            "{error:?}"
        );
        assert!(error.to_string().contains("something is writing to it"));

        let after = rows(store.as_ref(), "_Chunk_text").await;
        assert!(after.contains_key(&late.id));
        assert_eq!(after.len(), built.chunks.len() + 1);
    })
    .await;
}

#[test]
fn staging_names_fit_any_store() {
    let long_name = format!("{}_text", "A".repeat(80));
    let other = format!("B{}", &long_name[1..]);
    assert!(staging_collection_name(&long_name).len() < 63);
    assert_ne!(
        staging_collection_name(&long_name),
        staging_collection_name(&other)
    );
    assert!(staging_collection_name("DocumentChunk_text").starts_with(STAGING_PREFIX));
    // Python's name: `"__reembed_" + sha1(name).hexdigest()[:16]`.
    assert_eq!(
        staging_collection_name("DocumentChunk_text"),
        "__reembed_332734f38ea0a608"
    );
}
