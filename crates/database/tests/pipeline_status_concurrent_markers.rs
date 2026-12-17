#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code — panics are acceptable failures"
)]
//! Concurrent writes of `Data.pipeline_status` must not lose each other.
//!
//! The column is one JSON text value holding every pipeline's completion
//! markers, and one cognify run writes two of them on the same row: the
//! cognify marker (`mark_cognify_pipeline_status_complete`) and the
//! early-indexing marker (`mark_pipeline_status_complete(...,
//! "indexing_pipeline")`). Both used to read the column, edit the JSON and
//! write the whole value back, so when they interleaved the later write
//! dropped the earlier marker — and a document that finished cognify was
//! cognified again on the next run.
//!
//! Each round races the two markers, a clear of a third pipeline's entry and
//! a pinned re-add's refresh of the row (`refresh_pinned_data_row`, from a
//! snapshot read before the race) on a fresh row, and asserts every expected
//! entry survived. The refresh used to be a whole-row `update_data` that wrote
//! the snapshot's `pipeline_status` back over the markers.
//!
//! A second race replaces the row's content instead: the refresh changes
//! `content_hash` and resets `pipeline_status` while the two markers, computed
//! for the old content, are written. A marker that lost the race used to retry
//! on the reset value and land, marking content complete that no pipeline
//! processed; bound to the old content (`*_for_content`), it is dropped. Runs on a SQLite
//! file database — two pooled connections, so the writers really interleave
//! — and, when `TEST_POSTGRES_URL` is set, on a throwaway Postgres database.
//!
//! A third race has several re-adds of one row each merge their own key into
//! `external_metadata` through the two re-add refreshes (`refresh_data_row`,
//! `refresh_pinned_data_row`). Both used to write their merge unconditionally,
//! so the later of two writers that read the same row dropped the other's
//! key; they are now a compare-and-swap on the read (`DataRowSnapshot`), and a
//! stale writer re-reads and re-merges.
//!
//! A table-driven case changes each guarded column alone (a value replaced,
//! cleared, or set on an absent column) between a refresh's read and its
//! write, and expects both refreshes to go stale, so dropping any one
//! predicate of the guard fails it.
#![cfg(feature = "sqlite")]

use std::sync::Arc;

use cognee_database::ops::data::{
    DATA_ITEM_PROCESSING_COMPLETED, DATA_ROW_REFRESH_ATTEMPTS, DataRowRefresh, DataRowSnapshot,
    RowRefresh, clear_pipeline_status_for_data, create_data, get_data,
    mark_cognify_pipeline_status_complete, mark_cognify_pipeline_status_complete_for_content,
    mark_pipeline_status_complete, mark_pipeline_status_complete_for_content,
    pipeline_status_dataset_key, refresh_data_row, refresh_pinned_data_row, update_data,
};
use cognee_database::ops::datasets::{attach_data_to_dataset, create_dataset};
use cognee_database::{DatabaseConnection, connect, initialize};
use cognee_models::{Data, Dataset};
use serde_json::json;
use tokio::sync::Barrier;
use uuid::Uuid;

/// Rounds per backend: enough that the old read-modify-write lost a marker
/// in practically every run, while staying a few seconds on SQLite.
const ROUNDS: usize = 100;

const INDEXING: &str = "indexing_pipeline";
const OTHER: &str = "code_graph_pipeline";

async fn new_data(db: &DatabaseConnection, owner_id: Uuid, dataset_id: Uuid) -> Uuid {
    let data_id = Uuid::new_v4();
    let data = Data::builder(
        data_id,
        "race.txt",
        "file://race.txt",
        "file://race.txt",
        "txt",
        "text/plain",
        format!("hash_{data_id}"),
        owner_id,
    )
    .build();
    create_data(db, data).await.unwrap();
    attach_data_to_dataset(db, dataset_id, data_id)
        .await
        .unwrap();
    data_id
}

async fn run_races(db: DatabaseConnection) {
    let db = Arc::new(db);
    let owner_id = Uuid::new_v4();
    let dataset_id = Uuid::new_v4();
    create_dataset(
        &db,
        Dataset::new("race_ds".to_string(), owner_id, None, dataset_id),
    )
    .await
    .unwrap();
    let key = pipeline_status_dataset_key(dataset_id);

    for round in 0..ROUNDS {
        let data_id = new_data(&db, owner_id, dataset_id).await;
        // A third pipeline's marker for the same dataset, which the third
        // writer clears while the other two add theirs.
        let stored = get_data(&db, data_id).await.unwrap().unwrap();
        update_data(
            &db,
            Data {
                pipeline_status: Some(
                    json!({ OTHER: { key.clone(): DATA_ITEM_PROCESSING_COMPLETED } }).to_string(),
                ),
                ..stored
            },
        )
        .await
        .unwrap();

        // The pinned re-add's snapshot, read before the markers land; content
        // unchanged, so the refresh must leave `pipeline_status` alone.
        let snapshot = Data {
            name: format!("renamed-{round}.txt"),
            ..get_data(&db, data_id).await.unwrap().unwrap()
        };

        let barrier = Arc::new(Barrier::new(4));
        let cognify = {
            let (db, barrier) = (Arc::clone(&db), Arc::clone(&barrier));
            tokio::spawn(async move {
                barrier.wait().await;
                mark_cognify_pipeline_status_complete(&db, data_id, dataset_id).await
            })
        };
        let indexing = {
            let (db, barrier) = (Arc::clone(&db), Arc::clone(&barrier));
            tokio::spawn(async move {
                barrier.wait().await;
                mark_pipeline_status_complete(&db, data_id, dataset_id, INDEXING).await
            })
        };
        let clear = {
            let (db, barrier) = (Arc::clone(&db), Arc::clone(&barrier));
            tokio::spawn(async move {
                barrier.wait().await;
                clear_pipeline_status_for_data(&db, data_id, dataset_id, &[OTHER]).await
            })
        };
        let refresh = {
            let (db, barrier) = (Arc::clone(&db), Arc::clone(&barrier));
            tokio::spawn(async move {
                barrier.wait().await;
                // Content and metadata are as read: the markers racing it are
                // not part of the guard, so the refresh lands.
                refresh_pinned_data_row(&db, &snapshot, &DataRowSnapshot::from(&snapshot), false)
                    .await
            })
        };
        cognify.await.unwrap().unwrap();
        assert!(
            matches!(refresh.await.unwrap().unwrap(), RowRefresh::Written(_)),
            "round {round}: the markers do not make the refresh stale"
        );
        indexing.await.unwrap().unwrap();
        assert!(
            clear.await.unwrap().unwrap(),
            "round {round}: the clear must find the {OTHER} marker it removes"
        );

        let stored = get_data(&db, data_id).await.unwrap().unwrap();
        assert_eq!(
            stored.name,
            format!("renamed-{round}.txt"),
            "round {round}: the refresh landed"
        );
        let status = stored.pipeline_status.expect("pipeline_status written");
        let status: serde_json::Value = serde_json::from_str(&status).unwrap();
        assert_eq!(
            status,
            json!({
                "cognify_pipeline": { key.clone(): DATA_ITEM_PROCESSING_COMPLETED },
                INDEXING: { key.clone(): DATA_ITEM_PROCESSING_COMPLETED },
            }),
            "round {round}: a concurrent pipeline_status write was lost"
        );
    }
}

/// Each round races the two markers, bound to the row's current content,
/// against a pinned refresh that replaces the content (and so resets
/// `pipeline_status`), and asserts no marker survives on the new content.
async fn run_content_change_races(db: DatabaseConnection) {
    let db = Arc::new(db);
    let owner_id = Uuid::new_v4();
    let dataset_id = Uuid::new_v4();
    create_dataset(
        &db,
        Dataset::new("content_race_ds".to_string(), owner_id, None, dataset_id),
    )
    .await
    .unwrap();

    for round in 0..ROUNDS {
        let data_id = new_data(&db, owner_id, dataset_id).await;
        let old = get_data(&db, data_id).await.unwrap().unwrap();
        let old_hash = old.content_hash.clone();
        let expected = DataRowSnapshot::from(&old);
        let replaced = Data {
            content_hash: format!("new_hash_{data_id}"),
            raw_data_location: format!("file://new-{round}.txt"),
            ..old
        };

        let barrier = Arc::new(Barrier::new(3));
        let cognify = {
            let (db, barrier, hash) = (Arc::clone(&db), Arc::clone(&barrier), old_hash.clone());
            tokio::spawn(async move {
                barrier.wait().await;
                mark_cognify_pipeline_status_complete_for_content(&db, data_id, dataset_id, &hash)
                    .await
            })
        };
        let indexing = {
            let (db, barrier, hash) = (Arc::clone(&db), Arc::clone(&barrier), old_hash.clone());
            tokio::spawn(async move {
                barrier.wait().await;
                mark_pipeline_status_complete_for_content(&db, data_id, dataset_id, INDEXING, &hash)
                    .await
            })
        };
        let refresh = {
            let (db, barrier) = (Arc::clone(&db), Arc::clone(&barrier));
            tokio::spawn(async move {
                barrier.wait().await;
                refresh_pinned_data_row(&db, &replaced, &expected, true).await
            })
        };
        cognify.await.unwrap().unwrap();
        indexing.await.unwrap().unwrap();
        assert!(
            matches!(refresh.await.unwrap().unwrap(), RowRefresh::Written(_)),
            "round {round}: the markers do not make the refresh stale"
        );

        let stored = get_data(&db, data_id).await.unwrap().unwrap();
        assert_eq!(
            stored.content_hash,
            format!("new_hash_{data_id}"),
            "round {round}: the refresh landed"
        );
        assert_eq!(
            stored.pipeline_status, None,
            "round {round}: a marker for the replaced content survived on the new content"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stale_markers_do_not_survive_a_content_change_on_sqlite() {
    let dir = tempfile::tempdir().unwrap();
    let url = format!("sqlite://{}?mode=rwc", dir.path().join("race.db").display());
    let db = connect(&url).await.unwrap();
    initialize(&db).await.unwrap();
    run_content_change_races(db).await;
}

/// The content-change races on Postgres. Skipped when `TEST_POSTGRES_URL` is
/// unset; the run gets its own throwaway database.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stale_markers_do_not_survive_a_content_change_on_postgres() {
    let Some(base_url) = cognee_test_utils::test_postgres_url() else {
        eprintln!(
            "TEST_POSTGRES_URL not set — skipping stale_markers_do_not_survive_a_content_change_on_postgres"
        );
        return;
    };
    let tmp = cognee_test_utils::create_temp_postgres_db(&base_url)
        .await
        .expect("create temp Postgres database");
    let db = connect(tmp.url()).await.expect("connect to temp Postgres");
    initialize(&db).await.expect("migrate");
    let outcome = tokio::spawn(run_content_change_races(db)).await;
    tmp.cleanup().await;
    if let Err(err) = outcome {
        std::panic::resume_unwind(err.into_panic());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_pipeline_status_writes_survive_on_sqlite() {
    // A file, not `:memory:`: each in-memory connection is its own database,
    // so only a file lets the pool's connections race on one row.
    let dir = tempfile::tempdir().unwrap();
    let url = format!("sqlite://{}?mode=rwc", dir.path().join("race.db").display());
    let db = connect(&url).await.unwrap();
    initialize(&db).await.unwrap();
    run_races(db).await;
}

/// The same races on Postgres. Skipped when `TEST_POSTGRES_URL` is unset; the
/// run gets its own throwaway database.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_pipeline_status_writes_survive_on_postgres() {
    let Some(base_url) = cognee_test_utils::test_postgres_url() else {
        eprintln!(
            "TEST_POSTGRES_URL not set — skipping concurrent_pipeline_status_writes_survive_on_postgres"
        );
        return;
    };
    let tmp = cognee_test_utils::create_temp_postgres_db(&base_url)
        .await
        .expect("create temp Postgres database");
    let db = connect(tmp.url()).await.expect("connect to temp Postgres");
    initialize(&db).await.expect("migrate");
    // Race in a separate task so a failed round still drops the throwaway
    // database before the panic propagates.
    let outcome = tokio::spawn(run_races(db)).await;
    tmp.cleanup().await;
    if let Err(err) = outcome {
        std::panic::resume_unwind(err.into_panic());
    }
}

/// Writers per round of the metadata races: two through each re-add
/// refresh.
const METADATA_WRITERS: usize = 4;

/// Attempts a racing re-add gets before the round fails: the ingest
/// pipeline's own bound. Each writer lands once, so a writer is made stale
/// at most `METADATA_WRITERS - 1` times and never reaches it.
const METADATA_ATTEMPTS: usize = DATA_ROW_REFRESH_ATTEMPTS;

/// An unpinned re-add's refresh of `row`, writing `external_metadata`.
fn refresh_of(row: &Data, external_metadata: String) -> DataRowRefresh {
    DataRowRefresh {
        name: row.name.clone(),
        raw_data_location: row.raw_data_location.clone(),
        original_data_location: row.original_data_location.clone(),
        extension: row.extension.clone(),
        mime_type: row.mime_type.clone(),
        original_extension: row.original_extension.clone(),
        original_mime_type: row.original_mime_type.clone(),
        loader_engine: row.loader_engine.clone(),
        raw_content_hash: row.raw_content_hash.clone(),
        data_size: row.data_size,
        label: None,
        node_set: row.node_set.clone(),
        external_metadata: Some(external_metadata),
        system_metadata: None,
    }
}

/// `metadata` with `key: true` added, as a re-add's PATCH merges its item's
/// metadata into the stored object.
fn with_key(metadata: Option<&str>, key: &str) -> String {
    let mut map = match metadata.map(serde_json::from_str::<serde_json::Value>) {
        Some(Ok(serde_json::Value::Object(map))) => map,
        _ => serde_json::Map::new(),
    };
    map.insert(key.to_string(), json!(true));
    serde_json::Value::Object(map).to_string()
}

/// One re-add of `data_id` the way the ingest pipeline does it: read the row,
/// merge writer `writer`'s key into its metadata, and write the merge through
/// the unpinned add's refresh (even writers) or the pinned one's (odd),
/// guarded by the read; re-read and re-merge while the write is stale.
async fn merge_key(db: &DatabaseConnection, data_id: Uuid, writer: usize) {
    for _ in 0..METADATA_ATTEMPTS {
        let snapshot = get_data(db, data_id).await.unwrap().unwrap();
        let expected = DataRowSnapshot::from(&snapshot);
        let merged = with_key(snapshot.external_metadata.as_deref(), &format!("w{writer}"));
        // Let the other writers read the same row before this one writes.
        tokio::task::yield_now().await;
        let outcome = if writer.is_multiple_of(2) {
            refresh_data_row(db, data_id, &expected, &refresh_of(&snapshot, merged)).await
        } else {
            let row = Data {
                external_metadata: Some(merged),
                ..snapshot
            };
            refresh_pinned_data_row(db, &row, &expected, false).await
        };
        match outcome.unwrap() {
            RowRefresh::Written(_) => return,
            RowRefresh::Stale => {}
        }
    }
    panic!("writer {writer} stayed stale for {METADATA_ATTEMPTS} attempts");
}

/// Each round races [`METADATA_WRITERS`] re-adds of a fresh row, each merging
/// its own key into `external_metadata`, and asserts every key survived. The
/// refreshes used to write their merge unconditionally, so the later of two
/// writers that read the same row dropped the earlier one's key (a pinned
/// re-add and an unpinned add of the same content take different in-process
/// locks, and two processes take none).
async fn run_metadata_races(db: DatabaseConnection) {
    let db = Arc::new(db);
    let owner_id = Uuid::new_v4();
    let dataset_id = Uuid::new_v4();
    create_dataset(
        &db,
        Dataset::new("metadata_race_ds".to_string(), owner_id, None, dataset_id),
    )
    .await
    .unwrap();
    for round in 0..ROUNDS {
        let data_id = new_data(&db, owner_id, dataset_id).await;
        let barrier = Arc::new(Barrier::new(METADATA_WRITERS));
        let writers: Vec<_> = (0..METADATA_WRITERS)
            .map(|writer| {
                let (db, barrier) = (Arc::clone(&db), Arc::clone(&barrier));
                tokio::spawn(async move {
                    barrier.wait().await;
                    merge_key(&db, data_id, writer).await;
                })
            })
            .collect();
        for writer in writers {
            writer.await.unwrap();
        }
        let stored = get_data(&db, data_id).await.unwrap().unwrap();
        let metadata: serde_json::Value =
            serde_json::from_str(stored.external_metadata.as_deref().unwrap()).unwrap();
        for writer in 0..METADATA_WRITERS {
            assert_eq!(
                metadata[format!("w{writer}")],
                json!(true),
                "round {round}: writer {writer}'s key was lost: {metadata}"
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_metadata_refreshes_survive_on_sqlite() {
    let dir = tempfile::tempdir().unwrap();
    let url = format!("sqlite://{}?mode=rwc", dir.path().join("race.db").display());
    let db = connect(&url).await.unwrap();
    initialize(&db).await.unwrap();
    run_metadata_races(db).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_metadata_refreshes_survive_on_postgres() {
    let Some(base_url) = cognee_test_utils::test_postgres_url() else {
        eprintln!(
            "TEST_POSTGRES_URL not set — skipping concurrent_metadata_refreshes_survive_on_postgres"
        );
        return;
    };
    let tmp = cognee_test_utils::create_temp_postgres_db(&base_url)
        .await
        .expect("create temp Postgres database");
    let db = connect(tmp.url()).await.expect("connect to temp Postgres");
    initialize(&db).await.expect("migrate");
    let outcome = tokio::spawn(run_metadata_races(db)).await;
    tmp.cleanup().await;
    if let Err(err) = outcome {
        std::panic::resume_unwind(err.into_panic());
    }
}

/// One change to a guarded column, made by another writer between a
/// refresh's read and its write.
type ColumnChange = fn(&mut Data);

/// Every column of [`DataRowSnapshot`], changed one at a time: a value
/// replaced, a value cleared (`value → NULL`) and a value set on an absent
/// column (`NULL → value`). `true` starts from a row with every optional
/// column set, `false` from one with them all `NULL`.
fn guarded_column_changes() -> Vec<(&'static str, bool, ColumnChange)> {
    vec![
        ("content_hash", true, |d| {
            d.content_hash = "changed_hash".into()
        }),
        ("raw_data_location", true, |d| {
            d.raw_data_location = "file://moved.txt".into()
        }),
        ("original_data_location", true, |d| {
            d.original_data_location = "file://moved-original.txt".into()
        }),
        ("external_metadata", true, |d| {
            d.external_metadata = Some(r#"{"k":2}"#.into())
        }),
        ("external_metadata -> NULL", true, |d| {
            d.external_metadata = None
        }),
        ("NULL -> external_metadata", false, |d| {
            d.external_metadata = Some(r#"{"k":2}"#.into())
        }),
        ("node_set", true, |d| d.node_set = Some(r#"["b"]"#.into())),
        ("node_set -> NULL", true, |d| d.node_set = None),
        ("NULL -> node_set", false, |d| {
            d.node_set = Some(r#"["b"]"#.into())
        }),
        ("system_metadata", true, |d| {
            d.system_metadata = Some(r#"{"source":"code"}"#.into())
        }),
        ("system_metadata -> NULL", true, |d| {
            d.system_metadata = None
        }),
        ("NULL -> system_metadata", false, |d| {
            d.system_metadata = Some(r#"{"source":"code"}"#.into())
        }),
        ("label", true, |d| d.label = Some("other".into())),
        ("label -> NULL", true, |d| d.label = None),
        ("NULL -> label", false, |d| d.label = Some("other".into())),
        ("importance_weight", true, |d| {
            d.importance_weight = Some(0.75)
        }),
        ("importance_weight -> NULL", true, |d| {
            d.importance_weight = None
        }),
        ("NULL -> importance_weight", false, |d| {
            d.importance_weight = Some(0.75)
        }),
        ("owner_id", true, |d| d.owner_id = Uuid::new_v4()),
        ("tenant_id", true, |d| d.tenant_id = Some(Uuid::new_v4())),
        ("tenant_id -> NULL", true, |d| d.tenant_id = None),
        ("NULL -> tenant_id", false, |d| {
            d.tenant_id = Some(Uuid::new_v4())
        }),
    ]
}

/// Each guarded column, changed alone after the read, makes both re-add
/// refreshes stale and leaves the row as the other writer left it; the same
/// refreshes from a fresh read land. So no predicate of the guard can go
/// missing unnoticed.
async fn run_guard_cases(db: DatabaseConnection) {
    let owner_id = Uuid::new_v4();
    for (column, all_set, change) in guarded_column_changes() {
        let data_id = Uuid::new_v4();
        let mut row = Data::builder(
            data_id,
            "guard.txt",
            "file://guard.txt",
            "file://guard-original.txt",
            "txt",
            "text/plain",
            format!("hash_{data_id}"),
            owner_id,
        )
        .build();
        if all_set {
            row.external_metadata = Some(r#"{"k":1}"#.into());
            row.node_set = Some(r#"["a"]"#.into());
            row.system_metadata = Some(r#"{"source":"text"}"#.into());
            row.label = Some("label".into());
            row.importance_weight = Some(0.5);
            row.tenant_id = Some(Uuid::new_v4());
        }
        create_data(&db, row.clone()).await.unwrap();
        let read = get_data(&db, data_id).await.unwrap().unwrap();
        let expected = DataRowSnapshot::from(&read);

        let mut changed = read.clone();
        change(&mut changed);
        assert_ne!(
            DataRowSnapshot::from(&changed),
            expected,
            "{column}: the case changes a guarded column"
        );
        update_data(&db, changed).await.unwrap();
        let after_change = get_data(&db, data_id).await.unwrap().unwrap();

        let dedup = refresh_data_row(
            &db,
            data_id,
            &expected,
            &refresh_of(&read, r#"{"w":1}"#.into()),
        )
        .await
        .unwrap();
        assert_eq!(dedup, RowRefresh::Stale, "{column}: the unpinned refresh");
        let pinned = refresh_pinned_data_row(&db, &pinned_row_from(&read), &expected, false)
            .await
            .unwrap();
        assert_eq!(pinned, RowRefresh::Stale, "{column}: the pinned refresh");
        let untouched = get_data(&db, data_id).await.unwrap().unwrap();
        assert_eq!(
            DataRowSnapshot::from(&untouched),
            DataRowSnapshot::from(&after_change),
            "{column}: neither stale refresh wrote"
        );
        assert_eq!(
            untouched.name, "guard.txt",
            "{column}: neither stale refresh wrote"
        );

        let fresh = DataRowSnapshot::from(&after_change);
        assert!(
            matches!(
                refresh_pinned_data_row(&db, &pinned_row_from(&after_change), &fresh, false)
                    .await
                    .unwrap(),
                RowRefresh::Written(_)
            ),
            "{column}: a refresh from a fresh read lands"
        );
    }
}

/// A pinned refresh of `row` that renames it and changes nothing guarded.
fn pinned_row_from(row: &Data) -> Data {
    Data {
        name: "renamed.txt".into(),
        ..row.clone()
    }
}

#[tokio::test]
async fn every_guarded_column_makes_a_refresh_stale_on_sqlite() {
    let dir = tempfile::tempdir().unwrap();
    let url = format!(
        "sqlite://{}?mode=rwc",
        dir.path().join("guard.db").display()
    );
    let db = connect(&url).await.unwrap();
    initialize(&db).await.unwrap();
    run_guard_cases(db).await;
}

#[tokio::test]
async fn every_guarded_column_makes_a_refresh_stale_on_postgres() {
    let Some(base_url) = cognee_test_utils::test_postgres_url() else {
        eprintln!(
            "TEST_POSTGRES_URL not set — skipping every_guarded_column_makes_a_refresh_stale_on_postgres"
        );
        return;
    };
    let tmp = cognee_test_utils::create_temp_postgres_db(&base_url)
        .await
        .expect("create temp Postgres database");
    let db = connect(tmp.url()).await.expect("connect to temp Postgres");
    initialize(&db).await.expect("migrate");
    let outcome = tokio::spawn(run_guard_cases(db)).await;
    tmp.cleanup().await;
    if let Err(err) = outcome {
        std::panic::resume_unwind(err.into_panic());
    }
}
