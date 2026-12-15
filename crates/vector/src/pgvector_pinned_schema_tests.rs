//! Pinned-schema tests for [`super::PgVectorAdapter`] (SDK-2003).
//!
//! A per-dataset adapter of the shared-database mode connects with
//! `search_path = ds_…, public`. `public` stays on the path for the `vector`
//! extension, so a bare name this schema lacks resolves to `public`'s table of
//! the same name — which, in a database that also holds a public-mode store, is
//! someone else's data. These pin that a pinned adapter never reaches it: not
//! through a stale cache entry after `delete_collection`, and not after another
//! instance drops its schema.
//!
//! Same gating and isolation as `pgvector_index_tests`, whose `with_temp_db`
//! they use: a live Postgres with the `vector` extension via
//! `PGVECTOR_TEST_URL`, and a throwaway database per case.

use super::vector_index_tests::with_temp_db;
use super::{PgVectorAdapter, VectorDB};
use crate::models::VectorPoint;
use sea_orm::{ConnectionTrait, Database, DatabaseConnection, Statement};
use uuid::Uuid;

/// `url` pinned to `schema` the way `pg_dataset_handlers` pins a per-dataset
/// vector store (`search_path=<schema>,public`).
fn pinned_url(url: &str, schema: &str) -> String {
    let sep = if url.contains('?') { '&' } else { '?' };
    format!("{url}{sep}options=-c%20search_path%3D{schema}%2Cpublic")
}

async fn count(db: &DatabaseConnection, table: &str) -> i64 {
    db.query_one_raw(Statement::from_string(
        db.get_database_backend(),
        format!("SELECT count(*) AS n FROM {table}"),
    ))
    .await
    .unwrap()
    .unwrap()
    .try_get::<i64>("", "n")
    .unwrap()
}

async fn exists(db: &DatabaseConnection, table: &str) -> bool {
    db.query_one_raw(Statement::from_string(
        db.get_database_backend(),
        format!("SELECT to_regclass('{table}') IS NOT NULL AS present"),
    ))
    .await
    .unwrap()
    .unwrap()
    .try_get::<bool>("", "present")
    .unwrap()
}

const SENTINEL: Uuid = Uuid::from_u128(0x5e17);

/// A public-mode store holding `Entity_name` with one sentinel row — the
/// same-named `public` table a pinned schema's bare names would fall back to.
async fn public_twin(url: &str) -> PgVectorAdapter {
    let public = PgVectorAdapter::new(url, 4).await.unwrap();
    public.create_collection("Entity", "name", 4).await.unwrap();
    public
        .index_points(
            "Entity",
            "name",
            &[VectorPoint::new(SENTINEL, vec![1.0, 0.0, 0.0, 0.0])],
        )
        .await
        .unwrap();
    public
}

#[tokio::test]
async fn a_deleted_collection_on_a_pinned_schema_is_not_remembered() {
    with_temp_db(
        "a_deleted_collection_on_a_pinned_schema_is_not_remembered",
        |url| async move {
            let admin = Database::connect(&url).await.unwrap();
            let public = public_twin(&url).await;
            admin
                .execute_unprepared("CREATE SCHEMA ds_t")
                .await
                .unwrap();

            let pinned = PgVectorAdapter::new(&pinned_url(&url, "ds_t"), 4)
                .await
                .unwrap();
            assert_eq!(pinned.own_schema.as_deref(), Some("ds_t"));
            pinned.create_collection("Entity", "name", 4).await.unwrap();
            pinned
                .index_points(
                    "Entity",
                    "name",
                    &[VectorPoint::new(
                        Uuid::from_u128(1),
                        vec![0.0, 1.0, 0.0, 0.0],
                    )],
                )
                .await
                .unwrap();
            pinned.delete_collection("Entity", "name").await.unwrap();

            assert!(
                !pinned.has_collection("Entity", "name").await.unwrap(),
                "a collection deleted by this adapter must not stay cached as present"
            );
            assert!(!exists(&admin, r#"ds_t."Entity_name""#).await);

            // Recreating it must create *this* schema's table, and the write
            // must land there rather than in `public`'s twin.
            let created = pinned.create_collection("Entity", "name", 4).await;
            assert!(
                created.is_ok(),
                "recreating a deleted collection must not report it as existing: {created:?}"
            );
            pinned
                .index_points(
                    "Entity",
                    "name",
                    &[VectorPoint::new(
                        Uuid::from_u128(2),
                        vec![0.0, 0.0, 1.0, 0.0],
                    )],
                )
                .await
                .unwrap();
            assert_eq!(count(&admin, r#"ds_t."Entity_name""#).await, 1);
            assert_eq!(
                count(&admin, r#"public."Entity_name""#).await,
                1,
                "public's same-named table must still hold only its sentinel row"
            );

            pinned.close().await.unwrap();
            public.close().await.unwrap();
            drop(admin);
        },
    )
    .await;
}

#[tokio::test]
async fn a_pinned_adapter_never_falls_back_to_public_after_its_schema_is_dropped() {
    with_temp_db(
        "a_pinned_adapter_never_falls_back_to_public_after_its_schema_is_dropped",
        |url| async move {
            let admin = Database::connect(&url).await.unwrap();
            let public = public_twin(&url).await;
            admin
                .execute_unprepared("CREATE SCHEMA ds_t")
                .await
                .unwrap();
            let url_t = pinned_url(&url, "ds_t");

            // A: has its own `Entity_name`, so it is cached as known.
            let a = PgVectorAdapter::new(&url_t, 4).await.unwrap();
            a.create_collection("Entity", "name", 4).await.unwrap();
            a.index_points(
                "Entity",
                "name",
                &[VectorPoint::new(
                    Uuid::from_u128(1),
                    vec![0.0, 1.0, 0.0, 0.0],
                )],
            )
            .await
            .unwrap();
            // B: built on the same schema, with an empty cache, so its answers
            // come from the database.
            let b = PgVectorAdapter::new(&url_t, 4).await.unwrap();

            // Another instance deletes the dataset.
            admin
                .execute_unprepared("DROP SCHEMA ds_t CASCADE")
                .await
                .unwrap();

            let has = b.has_collection("Entity", "name").await;
            assert!(
                !matches!(has, Ok(true)),
                "with its schema gone, the collection must not be found (via public's registry): {has:?}"
            );

            let hits = a
                .search_similar("Entity", "name", &[1.0, 0.0, 0.0, 0.0], 10)
                .await;
            if let Ok(hits) = &hits {
                assert!(
                    hits.iter().all(|h| h.id != SENTINEL),
                    "a search must not return public's rows: {hits:?}"
                );
            }

            let write = a
                .index_points(
                    "Entity",
                    "name",
                    &[VectorPoint::new(
                        Uuid::from_u128(3),
                        vec![0.0, 0.0, 1.0, 0.0],
                    )],
                )
                .await;
            assert!(
                write.is_err(),
                "a write must fail, not land in public's table"
            );

            let created = b.create_collection("Other", "name", 4).await;
            assert!(
                created.is_err(),
                "create_collection must fail, not create a table in public"
            );
            assert!(!exists(&admin, r#"public."Other_name""#).await);

            let deleted = a.delete_collection("Entity", "name").await;
            assert!(
                deleted.is_err(),
                "delete_collection must fail on the missing registry"
            );

            // `public` is untouched throughout.
            assert!(exists(&admin, r#"public."Entity_name""#).await);
            assert_eq!(count(&admin, r#"public."Entity_name""#).await, 1);
            assert_eq!(count(&admin, "public._vector_collections").await, 1);

            a.close().await.unwrap();
            b.close().await.unwrap();
            public.close().await.unwrap();
            drop(admin);
        },
    )
    .await;
}

#[test]
fn quote_ident_doubles_embedded_quotes() {
    assert_eq!(super::quote_ident("ds_t"), r#""ds_t""#);
    assert_eq!(super::quote_ident(r#"a"b"#), r#""a""b""#);
}
