//! `VECTOR_COLLECTION_DIMENSIONS` on [`super::PgVectorAdapter`] (SDK-2076):
//! port of Python's `test_collection_vector_length_postgres.py`.
//!
//! A collection the setting names is created at its length — its
//! `_vector_collections` row and its `vector(N)` column — and keeps its HNSW
//! index; every vector written to it and every query is cut to that length;
//! a collection keeps the length it was created with, so one created before
//! the setting named it is refused on search, write and `score_by_ids`.
//! Python asserts its `HALFVEC(N)` DDL; this adapter stores `vector(N)`, so
//! these assert the registry width and the column's type modifier instead.
//!
//! Same gating and isolation as `pgvector_index_tests`, whose `with_temp_db`
//! they use: a live Postgres with the `vector` extension via
//! `PGVECTOR_TEST_URL`, and a throwaway database per case.

use super::vector_index_tests::with_temp_db;
use super::{PgVectorAdapter, VectorDB};
use crate::collection_vector_length::{CollectionDimensions, shorten_vector};
use crate::error::VectorDBError;
use crate::models::VectorPoint;
use sea_orm::{ConnectionTrait, Database, DatabaseConnection, Statement};
use serde_json::json;
use uuid::Uuid;

const MODEL_LENGTH: usize = 16;
const SHORT: usize = 8;

/// A deterministic vector of `MODEL_LENGTH` numbers for `text`.
fn model_vector(text: &str) -> Vec<f32> {
    crate::collection_vector_length::test_model_vector(text, MODEL_LENGTH)
}

fn entity(name: &str) -> VectorPoint {
    VectorPoint::new(Uuid::new_v4(), model_vector(name))
        .with_metadata("name", json!(name))
        .with_metadata("belongs_to_set", json!(["people"]))
}

fn short_entity_name() -> CollectionDimensions {
    CollectionDimensions::from_lengths([("Entity_name", SHORT)]).unwrap()
}

/// The collection's `_vector_collections.dimension`.
async fn registered_dimension(db: &DatabaseConnection, coll: &str) -> i32 {
    db.query_one_raw(Statement::from_string(
        db.get_database_backend(),
        format!("SELECT dimension FROM _vector_collections WHERE collection_name = '{coll}'"),
    ))
    .await
    .unwrap()
    .unwrap()
    .try_get("", "dimension")
    .unwrap()
}

/// The type of the collection table's `vector` column, e.g. `vector(8)`.
async fn column_type(db: &DatabaseConnection, coll: &str) -> String {
    db.query_one_raw(Statement::from_string(
        db.get_database_backend(),
        format!(
            "SELECT format_type(atttypid, atttypmod) AS t FROM pg_attribute \
             WHERE attrelid = '\"{coll}\"'::regclass AND attname = 'vector'"
        ),
    ))
    .await
    .unwrap()
    .unwrap()
    .try_get("", "t")
    .unwrap()
}

/// The vector stored for `id`, read back as text and parsed.
async fn stored_vector(db: &DatabaseConnection, coll: &str, id: Uuid) -> Vec<f32> {
    let text: String = db
        .query_one_raw(Statement::from_string(
            db.get_database_backend(),
            format!("SELECT vector::text AS v FROM \"{coll}\" WHERE id = '{id}'"),
        ))
        .await
        .unwrap()
        .unwrap()
        .try_get("", "v")
        .unwrap();
    text.trim_matches(|c| c == '[' || c == ']')
        .split(',')
        .map(|v| v.trim().parse().unwrap())
        .collect()
}

async fn hnsw_index_present(db: &DatabaseConnection, coll: &str) -> bool {
    PgVectorAdapter::vector_index_state(db, &PgVectorAdapter::vector_index_name(coll, true))
        .await
        .unwrap()
        == Some(true)
}

fn assert_close_to_zero(distance: f32) {
    assert!(distance.abs() < 1e-3, "{distance}");
}

#[tokio::test]
async fn a_collection_set_shorter_is_stored_and_searched_at_its_length() {
    with_temp_db(
        "a_collection_set_shorter_is_stored_and_searched_at_its_length",
        |url| async move {
            let adapter = PgVectorAdapter::new(&url, MODEL_LENGTH)
                .await
                .unwrap()
                .with_collection_dimensions(short_entity_name());
            let people: Vec<VectorPoint> = ["Ada", "Grace", "Hedy"].map(entity).into();
            adapter
                .create_collection("Entity", "name", MODEL_LENGTH)
                .await
                .unwrap();
            adapter
                .index_points("Entity", "name", &people)
                .await
                .unwrap();
            adapter
                .create_collection("EntityType", "name", MODEL_LENGTH)
                .await
                .unwrap();
            adapter
                .index_points("EntityType", "name", &[entity("person")])
                .await
                .unwrap();

            let db = Database::connect(&url).await.unwrap();
            assert_eq!(registered_dimension(&db, "Entity_name").await, SHORT as i32);
            assert_eq!(column_type(&db, "Entity_name").await, "vector(8)");
            assert_eq!(
                registered_dimension(&db, "EntityType_name").await,
                MODEL_LENGTH as i32
            );
            assert_eq!(column_type(&db, "EntityType_name").await, "vector(16)");
            assert!(
                hnsw_index_present(&db, "Entity_name").await,
                "the shorter collection keeps its HNSW index"
            );

            let stored = stored_vector(&db, "Entity_name", people[0].id).await;
            let expected = shorten_vector(&people[0].vector, SHORT).unwrap();
            assert_eq!(stored.len(), SHORT);
            for (got, want) in stored.iter().zip(expected.iter()) {
                assert!((got - want).abs() < 2e-3, "{stored:?} vs {expected:?}");
            }

            // Every query path takes a query of the model's length.
            let hits = adapter
                .search_similar("Entity", "name", &model_vector("Ada"), 1)
                .await
                .unwrap();
            assert_eq!(hits[0].id, people[0].id);
            assert_close_to_zero(hits[0].distance);
            let set = vec!["people".to_string()];
            let hits = adapter
                .search_similar_filtered(
                    "Entity",
                    "name",
                    &model_vector("Grace"),
                    1,
                    Some(&set),
                    "OR",
                )
                .await
                .unwrap();
            assert_eq!(hits[0].id, people[1].id);
            let batches = adapter
                .batch_search_similar(
                    "Entity",
                    "name",
                    &[model_vector("Grace"), model_vector("Hedy")],
                    1,
                )
                .await
                .unwrap();
            assert_eq!(
                batches.iter().map(|b| b[0].id).collect::<Vec<_>>(),
                [people[1].id, people[2].id]
            );
            let ids: Vec<Uuid> = people.iter().map(|p| p.id).collect();
            let scores = adapter
                .score_by_ids("Entity", "name", &ids, &model_vector("Hedy"))
                .await
                .unwrap()
                .unwrap();
            let nearest = scores
                .iter()
                .min_by(|a, b| a.distance.total_cmp(&b.distance))
                .unwrap();
            assert_eq!(nearest.id, people[2].id);
            let per_query = adapter
                .score_by_ids_batch("Entity", "name", &[people[1].id], &[model_vector("Grace")])
                .await
                .unwrap()
                .unwrap();
            assert_close_to_zero(per_query[0][0].distance);

            // A raw vector of the model's length is cut; one of the
            // collection's is taken as it is.
            let raw = VectorPoint::new(Uuid::new_v4(), model_vector("raw"));
            let cut = VectorPoint::new(
                Uuid::new_v4(),
                shorten_vector(&model_vector("cut"), SHORT)
                    .unwrap()
                    .into_owned(),
            );
            adapter
                .upsert_raw_vectors("Entity", "name", &[raw.clone(), cut.clone()])
                .await
                .unwrap();
            for (id, query) in [(raw.id, model_vector("raw")), (cut.id, model_vector("cut"))] {
                let scored = adapter
                    .score_by_ids("Entity", "name", &[id], &query)
                    .await
                    .unwrap()
                    .unwrap();
                assert_close_to_zero(scored[0].distance);
            }

            // A raw upsert creates a collection the setting names at its
            // length.
            let lengths =
                CollectionDimensions::from_lengths([("Entity_name", SHORT), ("Truth_vector", 4)])
                    .unwrap();
            let adapter = adapter.with_collection_dimensions(lengths);
            adapter
                .upsert_raw_vectors("Truth", "vector", &[entity("centroid")])
                .await
                .unwrap();
            assert_eq!(registered_dimension(&db, "Truth_vector").await, 4);
            assert_eq!(column_type(&db, "Truth_vector").await, "vector(4)");
        },
    )
    .await;
}

/// A changed setting does not change a collection that already exists: it is
/// refused until the collection is re-created. Re-embedding a dataset in place
/// (Python's `reembed_dataset`) is SDK-2172.
#[tokio::test]
async fn a_collection_keeps_its_length_once_created() {
    with_temp_db(
        "a_collection_keeps_its_length_once_created",
        |url| async move {
            let before = PgVectorAdapter::new(&url, MODEL_LENGTH).await.unwrap();
            let people: Vec<VectorPoint> = ["Ada", "Grace"].map(entity).into();
            before
                .create_collection("Entity", "name", MODEL_LENGTH)
                .await
                .unwrap();
            before
                .index_points("Entity", "name", &people)
                .await
                .unwrap();

            // The setting now names the collection: a restart with it set.
            let after = PgVectorAdapter::new(&url, MODEL_LENGTH)
                .await
                .unwrap()
                .with_collection_dimensions(short_entity_name());
            let refused = |error: VectorDBError, what: &str| {
                let mismatch = error
                    .collection_length_mismatch()
                    .unwrap_or_else(|| panic!("{what}: a length mismatch, got {error:?}"));
                assert_eq!(
                    (
                        mismatch.collection.as_str(),
                        mismatch.stored,
                        mismatch.configured
                    ),
                    ("Entity_name", MODEL_LENGTH, SHORT),
                    "{what}"
                );
            };
            refused(
                after
                    .search_similar("Entity", "name", &model_vector("Ada"), 1)
                    .await
                    .unwrap_err(),
                "search_similar",
            );
            refused(
                after
                    .index_points("Entity", "name", &[entity("Hedy")])
                    .await
                    .unwrap_err(),
                "index_points",
            );
            refused(
                after
                    .score_by_ids("Entity", "name", &[people[0].id], &model_vector("x"))
                    .await
                    .unwrap_err(),
                "score_by_ids",
            );
            refused(
                after
                    .score_by_ids_batch("Entity", "name", &[people[0].id], &[model_vector("x")])
                    .await
                    .unwrap_err(),
                "score_by_ids_batch",
            );
            refused(
                after
                    .batch_search_similar("Entity", "name", &[model_vector("x")], 1)
                    .await
                    .unwrap_err(),
                "batch_search_similar",
            );
            refused(
                after
                    .upsert_raw_vectors("Entity", "name", &[entity("Hedy")])
                    .await
                    .unwrap_err(),
                "upsert_raw_vectors",
            );
            assert_eq!(after.collection_size("Entity", "name").await.unwrap(), 2);
        },
    )
    .await;
}

/// `list_point_ids` and `retrieve_points` read every row back, the vector at
/// the length the collection stores (SDK-2172).
#[tokio::test]
async fn rows_are_listed_and_read_back_with_their_vectors() {
    with_temp_db(
        "rows_are_listed_and_read_back_with_their_vectors",
        |url| async move {
            let adapter = PgVectorAdapter::new(&url, MODEL_LENGTH)
                .await
                .unwrap()
                .with_collection_dimensions(short_entity_name());
            assert!(
                adapter
                    .list_point_ids("Entity", "name")
                    .await
                    .unwrap()
                    .is_empty()
            );
            assert!(
                adapter
                    .retrieve_points("Entity", "name", &[Uuid::new_v4()])
                    .await
                    .unwrap()
                    .is_empty()
            );
            let people: Vec<VectorPoint> = ["Ada", "Grace"].map(entity).into();
            adapter
                .create_collection("Entity", "name", MODEL_LENGTH)
                .await
                .unwrap();
            adapter
                .index_points("Entity", "name", &people)
                .await
                .unwrap();

            let mut listed = adapter.list_point_ids("Entity", "name").await.unwrap();
            listed.sort();
            let mut expected: Vec<Uuid> = people.iter().map(|p| p.id).collect();
            expected.sort();
            assert_eq!(listed, expected);

            let read = adapter
                .retrieve_points("Entity", "name", &[people[0].id])
                .await
                .unwrap();
            assert_eq!(read.len(), 1);
            assert_eq!(read[0].metadata["name"], json!("Ada"));
            let stored = shorten_vector(&people[0].vector, SHORT).unwrap();
            assert_eq!(read[0].vector.len(), SHORT);
            for (got, want) in read[0].vector.iter().zip(stored.iter()) {
                assert!((got - want).abs() < 1e-6, "{got} != {want}");
            }
        },
    )
    .await;
}
