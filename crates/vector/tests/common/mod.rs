#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code — panics are acceptable failures"
)]
// Each integration binary (brute-force, pgvector, …) pulls in this shared
// module but exercises a different subset of the contract helpers, so the
// unused ones would otherwise trip dead-code warnings per test crate.
#![allow(dead_code)]
//! Shared VectorDB contract tests.
//!
//! Each function exercises one aspect of the [`VectorDB`] trait and can be
//! called with *any* backend (Qdrant, PgVector, Mock, …). Backend-specific
//! integration tests just need to construct their adapter and call these
//! helpers.

use cognee_vector::{VectorDB, VectorDBError, VectorPoint};
use serde_json::json;
use uuid::Uuid;

// -- collection lifecycle ---------------------------------------------------

pub async fn test_create_and_has_collection(db: &dyn VectorDB) {
    db.create_collection("DocChunk", "text", 3).await.unwrap();
    assert!(db.has_collection("DocChunk", "text").await.unwrap());
    assert!(!db.has_collection("DocChunk", "other").await.unwrap());
}

pub async fn test_create_duplicate_errors(db: &dyn VectorDB) {
    db.create_collection("Entity", "name", 3).await.unwrap();
    let err = db.create_collection("Entity", "name", 3).await;
    assert!(
        matches!(err, Err(VectorDBError::CollectionExists(_))),
        "duplicate create should return CollectionExists, got {err:?}"
    );
}

pub async fn test_delete_collection(db: &dyn VectorDB) {
    db.create_collection("Del", "field", 2).await.unwrap();
    assert!(db.has_collection("Del", "field").await.unwrap());

    db.delete_collection("Del", "field").await.unwrap();
    assert!(!db.has_collection("Del", "field").await.unwrap());
}

pub async fn test_list_collections(db: &dyn VectorDB) {
    db.create_collection("Alpha", "text", 3).await.unwrap();
    db.create_collection("Beta", "name", 3).await.unwrap();

    let mut cols = db.list_collections().await.unwrap();
    // Filter to only the ones we created (shared DB may have others).
    cols.retain(|(dt, _)| dt == "Alpha" || dt == "Beta");
    cols.sort();

    assert_eq!(cols.len(), 2);
    assert!(cols.contains(&("Alpha".into(), "text".into())));
    assert!(cols.contains(&("Beta".into(), "name".into())));
}

// -- indexing & size --------------------------------------------------------

pub async fn test_index_and_collection_size(db: &dyn VectorDB) {
    db.create_collection("Size", "f", 2).await.unwrap();

    let points = vec![
        VectorPoint::new(Uuid::new_v4(), vec![1.0, 0.0]),
        VectorPoint::new(Uuid::new_v4(), vec![0.0, 1.0]),
    ];
    db.index_points("Size", "f", &points).await.unwrap();

    assert_eq!(db.collection_size("Size", "f").await.unwrap(), 2);
}

pub async fn test_empty_points_index(db: &dyn VectorDB) {
    db.create_collection("Empty", "f", 2).await.unwrap();
    let empty: Vec<VectorPoint> = vec![];
    db.index_points("Empty", "f", &empty).await.unwrap();
    assert_eq!(db.collection_size("Empty", "f").await.unwrap(), 0);
}

pub async fn test_dimension_validation(db: &dyn VectorDB) {
    db.create_collection("Dim", "f", 3).await.unwrap();

    let points = vec![
        VectorPoint::new(Uuid::new_v4(), vec![1.0, 0.0, 0.0]),
        VectorPoint::new(Uuid::new_v4(), vec![0.0, 1.0]), // wrong dim
    ];

    let err = db.index_points("Dim", "f", &points).await;
    assert!(
        matches!(err, Err(VectorDBError::DimensionMismatch { .. })),
        "mismatched dimensions should error, got {err:?}"
    );
}

pub async fn test_upsert_overwrites(db: &dyn VectorDB) {
    db.create_collection("Upsert", "f", 2).await.unwrap();

    let id = Uuid::new_v4();
    let original = vec![VectorPoint::new(id, vec![1.0, 0.0]).with_metadata("v", json!(1))];
    db.index_points("Upsert", "f", &original).await.unwrap();
    assert_eq!(db.collection_size("Upsert", "f").await.unwrap(), 1);

    // Re-index same ID with different vector/metadata — should upsert, not
    // create a second row.
    let updated = vec![VectorPoint::new(id, vec![0.0, 1.0]).with_metadata("v", json!(2))];
    db.index_points("Upsert", "f", &updated).await.unwrap();
    assert_eq!(db.collection_size("Upsert", "f").await.unwrap(), 1);

    // Verify the updated metadata is returned.
    let results = db
        .search_similar("Upsert", "f", &[0.0, 1.0], 1)
        .await
        .unwrap();
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].id, id);
    assert_eq!(results[0].metadata.get("v"), Some(&json!(2)));
}

/// Regression test for the in-batch duplicate-id upsert failure.
///
/// Point ids are content-addressed (UUID v5 of the content) and the cognify
/// indexer emits **one point per occurrence** — one per edge for the
/// `EdgeType_relationship_name` index. A corpus with thousands of edges over a
/// small relationship vocabulary therefore hands `index_points` a list in which
/// the same id appears many times. The pgvector adapter batched that list into
/// 100-row `INSERT … ON CONFLICT (id) DO UPDATE` statements without folding the
/// repeats, and Postgres aborts any statement whose conflict target is touched
/// twice:
///
/// ```text
/// Storage error: Execution Error: error returned from database:
/// ON CONFLICT DO UPDATE command cannot affect row a second time
/// ```
///
/// Observed in production on `Storage=aurora` cells cognifying *Alice's
/// Adventures in Wonderland*: extraction produced 800 nodes / 2166 edges, the
/// index write threw, and the pipeline's rollback sweep deleted all of it —
/// every later search then answered from an empty graph. The same corpus on
/// LanceDB passed, so the divergence was purely in the vector write.
///
/// The list below is deliberately larger than the adapter's `BATCH_SIZE` (100)
/// and repeats ids **both inside a single chunk and across chunk boundaries**:
/// 250 points over 60 distinct ids means id *k* appears at indices *k*, *k*+60,
/// *k*+120, *k*+180 (and *k*+240 for *k* < 10), so chunk 0 alone (indices 0..99)
/// already contains ids 0..39 twice. A duplicate pair in a five-point list would
/// never reach the failing statement.
///
/// Each occurrence carries a different `dataset_id`, so the assertions also pin
/// the folding *semantics*: one row per distinct id, with the duplicates'
/// dataset membership unioned rather than last-one-wins. Run against every
/// adapter, since the three must agree on this input.
pub async fn test_index_points_folds_duplicate_ids_within_a_batch(db: &dyn VectorDB) {
    const DISTINCT: usize = 60;
    const TOTAL: usize = 250;

    db.create_collection("DupBatch", "text", 3).await.unwrap();

    // Same id ⇒ same content ⇒ same vector, as the content-addressed caller
    // would produce; only the dataset tag varies between occurrences.
    let vector_for = |k: usize| {
        let f = k as f32;
        vec![1.0 + f, 2.0 + f, 3.0 + f]
    };
    let id_for = |k: usize| Uuid::from_u128(0xD0_0000 + k as u128);

    let points: Vec<VectorPoint> = (0..TOTAL)
        .map(|i| {
            let k = i % DISTINCT;
            let occurrence = i / DISTINCT;
            VectorPoint::new(id_for(k), vector_for(k))
                .with_metadata("text", json!(format!("relationship-{k}")))
                .with_metadata("dataset_id", json!(format!("dup-batch-ds-{occurrence}")))
        })
        .collect();

    // On the unfixed adapter this is where it blows up.
    db.index_points("DupBatch", "text", &points)
        .await
        .expect("a batch repeating content-addressed ids must upsert, not abort");

    assert_eq!(
        db.collection_size("DupBatch", "text").await.unwrap(),
        DISTINCT,
        "{TOTAL} points over {DISTINCT} distinct ids must collapse to {DISTINCT} rows"
    );

    let ids: Vec<Uuid> = (0..DISTINCT).map(id_for).collect();
    let rows = db.retrieve("DupBatch", "text", &ids).await.unwrap();
    assert_eq!(
        rows.len(),
        DISTINCT,
        "every distinct id must be retrievable"
    );

    for row in &rows {
        let k = ids
            .iter()
            .position(|id| *id == row.id)
            .expect("retrieve must not invent ids that were never indexed");
        assert_eq!(
            row.metadata.get("text"),
            Some(&json!(format!("relationship-{k}"))),
            "row {k} kept the wrong point's metadata"
        );

        // id k occurs once per full sweep of the 60 distinct ids; the tail of
        // the list gives the first 10 ids a fifth occurrence.
        let occurrences = if k < TOTAL % DISTINCT {
            TOTAL / DISTINCT + 1
        } else {
            TOTAL / DISTINCT
        };
        let expected: Vec<String> = (0..occurrences)
            .map(|o| format!("dup-batch-ds-{o}"))
            .collect();
        let members: Vec<String> = row
            .metadata
            .get("dataset_ids")
            .and_then(|v| v.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        assert_eq!(
            members, expected,
            "row {k} must carry the union of every duplicate's dataset membership, \
             oldest first — a naive last-one-wins fold would leave only the last"
        );
    }
}

// -- search -----------------------------------------------------------------

pub async fn test_index_and_search(db: &dyn VectorDB) {
    db.create_collection("Search", "name", 3).await.unwrap();

    let points = vec![
        VectorPoint::new(Uuid::new_v4(), vec![1.0, 0.0, 0.0])
            .with_metadata("name", json!("Cognee")),
        VectorPoint::new(Uuid::new_v4(), vec![0.0, 1.0, 0.0])
            .with_metadata("name", json!("Knowledge")),
        VectorPoint::new(Uuid::new_v4(), vec![0.0, 0.0, 1.0]).with_metadata("name", json!("Rust")),
    ];
    db.index_points("Search", "name", &points).await.unwrap();

    let results = db
        .search_similar("Search", "name", &[1.0, 0.0, 0.0], 2)
        .await
        .unwrap();

    assert_eq!(results.len(), 2);
    // The score is the raw cosine distance, lower = closer, ascending: the
    // exact-match vector leads at ~0.0, an orthogonal one follows at ~1.0.
    assert_eq!(results[0].id, points[0].id, "the exact match must lead");
    assert!(
        results[0].distance <= results[1].distance,
        "results should be ordered by distance ascending"
    );
    assert!(results[0].distance.abs() < 1e-3, "{}", results[0].distance);
    assert!(
        (results[1].distance - 1.0).abs() < 1e-3,
        "{}",
        results[1].distance
    );
}

pub async fn test_search_returns_top_k(db: &dyn VectorDB) {
    db.create_collection("TopK", "f", 2).await.unwrap();

    let points: Vec<VectorPoint> = (0..10)
        .map(|i| {
            VectorPoint::new(
                Uuid::new_v4(),
                vec![i as f32 / 10.0, 1.0 - (i as f32 / 10.0)],
            )
        })
        .collect();
    db.index_points("TopK", "f", &points).await.unwrap();

    let results = db
        .search_similar("TopK", "f", &[0.5, 0.5], 3)
        .await
        .unwrap();
    assert_eq!(results.len(), 3);
}

pub async fn test_metadata_preserved(db: &dyn VectorDB) {
    db.create_collection("Meta", "f", 2).await.unwrap();

    let id = Uuid::new_v4();
    let points = vec![
        VectorPoint::new(id, vec![1.0, 0.0])
            .with_metadata("type", json!("DocumentChunk"))
            .with_metadata("document_id", json!("doc-123"))
            .with_metadata("chunk_index", json!(42)),
    ];
    db.index_points("Meta", "f", &points).await.unwrap();

    let results = db
        .search_similar("Meta", "f", &[1.0, 0.0], 1)
        .await
        .unwrap();

    assert_eq!(results.len(), 1);
    assert_eq!(
        results[0].metadata.get("type"),
        Some(&json!("DocumentChunk"))
    );
    assert_eq!(
        results[0].metadata.get("document_id"),
        Some(&json!("doc-123"))
    );
    assert_eq!(results[0].metadata.get("chunk_index"), Some(&json!(42)));
}

pub async fn test_uuid_round_trip(db: &dyn VectorDB) {
    db.create_collection("UUID", "f", 2).await.unwrap();

    let stored_id = Uuid::parse_str("f7ab8d87-553f-4509-b595-463cedc998be").unwrap();
    let points = vec![VectorPoint::new(stored_id, vec![1.0, 0.0])];
    db.index_points("UUID", "f", &points).await.unwrap();

    let results = db
        .search_similar("UUID", "f", &[1.0, 0.0], 1)
        .await
        .unwrap();

    assert_eq!(results.len(), 1);
    assert_eq!(
        results[0].id, stored_id,
        "UUID round-trip must preserve all 128 bits"
    );
}

// -- filtered search (node-set filter-then-limit, finding F9) ----------------

/// The scenario the old client-side over-fetch cap could silently drop: many
/// out-of-set points, all maximally aligned with the query, outrank a few
/// slightly off-axis in-set points. A limit-then-filter over a small window
/// returns zero in-set rows; a correct server-side filter-then-limit keeps them.
pub async fn test_search_similar_filtered_filter_then_limit(db: &dyn VectorDB) {
    db.create_collection("Filt", "f", 2).await.unwrap();

    let mut points = Vec::new();
    for _ in 0..64 {
        points.push(
            VectorPoint::new(Uuid::new_v4(), vec![1.0, 0.0])
                .with_metadata("belongs_to_set", json!(["drop"])),
        );
    }
    let keep1 = Uuid::new_v4();
    let keep2 = Uuid::new_v4();
    points.push(
        VectorPoint::new(keep1, vec![0.8, 0.6]).with_metadata("belongs_to_set", json!(["keep"])),
    );
    points.push(
        VectorPoint::new(keep2, vec![0.8, 0.6]).with_metadata("belongs_to_set", json!(["keep"])),
    );
    db.index_points("Filt", "f", &points).await.unwrap();

    let names = vec!["keep".to_string()];
    let results = db
        .search_similar_filtered("Filt", "f", &[1.0, 0.0], 2, Some(&names), "OR")
        .await
        .unwrap();
    let got: std::collections::HashSet<Uuid> = results.iter().map(|r| r.id).collect();
    let want: std::collections::HashSet<Uuid> = [keep1, keep2].into_iter().collect();
    assert_eq!(
        got, want,
        "both in-set points must survive server-side filter-then-limit"
    );
}

/// Membership semantics must mirror `payload_matches_node_filter`: object
/// entries match by `name`; bare-string dataset-id entries do NOT match a
/// NodeSet-name request (only their literal string).
pub async fn test_search_similar_filtered_semantics(db: &dyn VectorDB) {
    db.create_collection("FiltSem", "f", 2).await.unwrap();
    let obj_alpha = Uuid::new_v4();
    let bare_dataset = Uuid::new_v4();
    let obj_beta = Uuid::new_v4();
    db.index_points(
        "FiltSem",
        "f",
        &[
            VectorPoint::new(obj_alpha, vec![1.0, 0.0]).with_metadata(
                "belongs_to_set",
                json!([{"id": "1", "name": "alpha", "type": "NodeSet"}]),
            ),
            VectorPoint::new(bare_dataset, vec![1.0, 0.0])
                .with_metadata("belongs_to_set", json!(["dataset-xyz"])),
            VectorPoint::new(obj_beta, vec![1.0, 0.0]).with_metadata(
                "belongs_to_set",
                json!([{"id": "2", "name": "beta", "type": "NodeSet"}]),
            ),
        ],
    )
    .await
    .unwrap();

    // Object-shape entry matches by its `name`.
    let r = db
        .search_similar_filtered(
            "FiltSem",
            "f",
            &[1.0, 0.0],
            10,
            Some(&["alpha".to_string()]),
            "OR",
        )
        .await
        .unwrap();
    let got: std::collections::HashSet<Uuid> = r.iter().map(|r| r.id).collect();
    assert_eq!(got, [obj_alpha].into_iter().collect());

    // Requesting NodeSet names pulls in ONLY the object entries, never the
    // bare-string dataset-id row.
    let r = db
        .search_similar_filtered(
            "FiltSem",
            "f",
            &[1.0, 0.0],
            10,
            Some(&["alpha".to_string(), "beta".to_string()]),
            "OR",
        )
        .await
        .unwrap();
    let got: std::collections::HashSet<Uuid> = r.iter().map(|r| r.id).collect();
    assert_eq!(
        got,
        [obj_alpha, obj_beta].into_iter().collect(),
        "bare dataset-id entry must not match NodeSet names"
    );

    // The bare-string entry matches its own literal.
    let r = db
        .search_similar_filtered(
            "FiltSem",
            "f",
            &[1.0, 0.0],
            10,
            Some(&["dataset-xyz".to_string()]),
            "OR",
        )
        .await
        .unwrap();
    let got: std::collections::HashSet<Uuid> = r.iter().map(|r| r.id).collect();
    assert_eq!(got, [bare_dataset].into_iter().collect());
}

/// `"AND"` requires the requested names to be a subset of the row's set;
/// anything else is `"OR"` (non-empty intersection).
pub async fn test_search_similar_filtered_and_vs_or(db: &dyn VectorDB) {
    db.create_collection("FiltAndOr", "f", 2).await.unwrap();
    let both = Uuid::new_v4();
    let only_a = Uuid::new_v4();
    db.index_points(
        "FiltAndOr",
        "f",
        &[
            VectorPoint::new(both, vec![1.0, 0.0])
                .with_metadata("belongs_to_set", json!(["a", "b"])),
            VectorPoint::new(only_a, vec![1.0, 0.0]).with_metadata("belongs_to_set", json!(["a"])),
        ],
    )
    .await
    .unwrap();

    let req = vec!["a".to_string(), "b".to_string()];
    // OR: both rows intersect {a, b}.
    let r = db
        .search_similar_filtered("FiltAndOr", "f", &[1.0, 0.0], 10, Some(&req), "OR")
        .await
        .unwrap();
    let got: std::collections::HashSet<Uuid> = r.iter().map(|r| r.id).collect();
    assert_eq!(got, [both, only_a].into_iter().collect());

    // AND: only the row containing BOTH a and b.
    let r = db
        .search_similar_filtered("FiltAndOr", "f", &[1.0, 0.0], 10, Some(&req), "AND")
        .await
        .unwrap();
    let got: std::collections::HashSet<Uuid> = r.iter().map(|r| r.id).collect();
    assert_eq!(got, [both].into_iter().collect());
}

/// A `None`/empty filter returns all rows — including those with no
/// `belongs_to_set` at all — identical to plain `search_similar`.
pub async fn test_search_similar_filtered_none_matches_all(db: &dyn VectorDB) {
    db.create_collection("FiltNone", "f", 2).await.unwrap();
    let tagged = Uuid::new_v4();
    let untagged = Uuid::new_v4();
    db.index_points(
        "FiltNone",
        "f",
        &[
            VectorPoint::new(tagged, vec![1.0, 0.0]).with_metadata("belongs_to_set", json!(["x"])),
            VectorPoint::new(untagged, vec![1.0, 0.0]),
        ],
    )
    .await
    .unwrap();

    let r = db
        .search_similar_filtered("FiltNone", "f", &[1.0, 0.0], 10, None, "OR")
        .await
        .unwrap();
    assert_eq!(
        r.len(),
        2,
        "None filter returns every row, including untagged ones"
    );

    // An empty name slice behaves as no filter too.
    let empty: Vec<String> = vec![];
    let r = db
        .search_similar_filtered("FiltNone", "f", &[1.0, 0.0], 10, Some(&empty), "AND")
        .await
        .unwrap();
    assert_eq!(r.len(), 2, "empty node_name behaves as no filter");
}

// -- NaN ordering -----------------------------------------------------------

/// A row whose vector has a NaN component has a NaN distance to every query.
/// The ascending distance order puts it LAST, after every real row (a plain
/// `total_cmp` would rank a NaN first or last depending on its sign bit), in
/// both `search_similar` and `search_similar_filtered`, filtered or not. Only
/// for stores that accept such a vector at index time (the in-memory scans).
pub async fn test_nan_vector_ranks_last(db: &dyn VectorDB) {
    db.create_collection("NanLast", "f", 2).await.unwrap();
    let nan = Uuid::new_v4();
    let near = Uuid::new_v4();
    let mid = Uuid::new_v4();
    let far = Uuid::new_v4();
    let tag = |p: VectorPoint| p.with_metadata("belongs_to_set", json!(["s"]));
    // The NaN row goes in first so insertion order cannot put it last.
    db.index_points(
        "NanLast",
        "f",
        &[
            tag(VectorPoint::new(nan, vec![f32::NAN, 0.0])),
            tag(VectorPoint::new(far, vec![-1.0, 0.0])),
            tag(VectorPoint::new(near, vec![1.0, 0.0])),
            tag(VectorPoint::new(mid, vec![0.0, 1.0])),
        ],
    )
    .await
    .unwrap();

    let query = [1.0, 0.0];
    let names = vec!["s".to_string()];
    let runs = [
        (
            "search_similar",
            db.search_similar("NanLast", "f", &query, 10).await.unwrap(),
        ),
        (
            "search_similar_filtered (no filter)",
            db.search_similar_filtered("NanLast", "f", &query, 10, None, "OR")
                .await
                .unwrap(),
        ),
        (
            "search_similar_filtered (filter)",
            db.search_similar_filtered("NanLast", "f", &query, 10, Some(&names), "OR")
                .await
                .unwrap(),
        ),
    ];
    for (method, r) in runs {
        let ids: Vec<Uuid> = r.iter().map(|r| r.id).collect();
        assert_eq!(ids, vec![near, mid, far, nan], "{method}: NaN row last");
        assert!(r[3].distance.is_nan(), "{method}: {}", r[3].distance);
        assert!(r[..3].iter().all(|r| r.distance.is_finite()), "{method}");
    }

    // A top_k that cuts the tail drops the NaN row, never a real one.
    let r = db.search_similar("NanLast", "f", &query, 3).await.unwrap();
    let ids: Vec<Uuid> = r.iter().map(|r| r.id).collect();
    assert_eq!(
        ids,
        vec![near, mid, far],
        "top_k truncation drops NaN first"
    );
}

// -- deletion ---------------------------------------------------------------

pub async fn test_delete_points(db: &dyn VectorDB) {
    db.create_collection("DelPts", "f", 2).await.unwrap();

    let id1 = Uuid::new_v4();
    let id2 = Uuid::new_v4();
    let points = vec![
        VectorPoint::new(id1, vec![1.0, 0.0]),
        VectorPoint::new(id2, vec![0.0, 1.0]),
    ];
    db.index_points("DelPts", "f", &points).await.unwrap();
    assert_eq!(db.collection_size("DelPts", "f").await.unwrap(), 2);

    db.delete_points("DelPts", "f", &[id1]).await.unwrap();
    assert_eq!(db.collection_size("DelPts", "f").await.unwrap(), 1);
}

// -- retrieve ---------------------------------------------------------------

pub async fn test_retrieve_round_trip(db: &dyn VectorDB) {
    db.create_collection("Retr", "f", 2).await.unwrap();
    let id1 = Uuid::new_v4();
    let id2 = Uuid::new_v4();
    let id3 = Uuid::new_v4();
    let points = vec![
        VectorPoint::new(id1, vec![1.0, 0.0]).with_metadata("k", json!("v1")),
        VectorPoint::new(id2, vec![0.0, 1.0]).with_metadata("k", json!("v2")),
        VectorPoint::new(id3, vec![1.0, 1.0]).with_metadata("k", json!("v3")),
    ];
    db.index_points("Retr", "f", &points).await.unwrap();

    let unknown = Uuid::new_v4();
    // Subset + a duplicated id + a nonexistent id, all in one call.
    let results = db
        .retrieve("Retr", "f", &[id1, id1, id2, unknown])
        .await
        .unwrap();

    // Order-independent set equality against the requested-known ids.
    let got: std::collections::HashSet<Uuid> = results.iter().map(|r| r.id).collect();
    let want: std::collections::HashSet<Uuid> = [id1, id2].into_iter().collect();
    assert_eq!(
        got, want,
        "retrieve should return exactly the known requested ids"
    );
    for r in &results {
        assert_eq!(r.distance, 0.0, "retrieve always sets distance to 0.0");
    }
    let r1 = results.iter().find(|r| r.id == id1).unwrap();
    assert_eq!(r1.metadata.get("k"), Some(&json!("v1")));
}

/// `score_by_ids` scores exactly the requested ids that exist, with no top-k
/// cutoff, on `search_similar`'s cosine-distance scale, and answers `[]` for empty
/// ids or a missing collection.
pub async fn test_score_by_ids(db: &dyn VectorDB) {
    db.create_collection("ScoreIds", "f", 2).await.unwrap();
    let near = Uuid::new_v4();
    let mid = Uuid::new_v4();
    let far = Uuid::new_v4();
    let points = vec![
        VectorPoint::new(near, vec![1.0, 0.0]).with_metadata("dataset_id", json!("ds")),
        VectorPoint::new(mid, vec![0.6, 0.8]),
        VectorPoint::new(far, vec![-1.0, 0.0]),
    ];
    db.index_points("ScoreIds", "f", &points).await.unwrap();

    let query = [1.0, 0.0];
    let scored = db
        .score_by_ids("ScoreIds", "f", &[mid, far, Uuid::new_v4()], &query)
        .await
        .unwrap()
        .expect("this adapter implements score_by_ids");
    let by_id: std::collections::HashMap<Uuid, f32> =
        scored.iter().map(|r| (r.id, r.distance)).collect();
    assert_eq!(by_id.len(), 2, "exactly the known requested ids: {by_id:?}");
    // The farthest row is scored too: no ANN index or top-k may drop it.
    // Cosine distance: 1 - 0.6 and 1 - (-1).
    assert!((by_id[&mid] - 0.4).abs() < 1e-3, "{by_id:?}");
    assert!((by_id[&far] - 2.0).abs() < 1e-3, "{by_id:?}");

    let near_hit = db
        .score_by_ids("ScoreIds", "f", &[near], &query)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(near_hit[0].metadata.get("dataset_id"), Some(&json!("ds")));

    let empty = db
        .score_by_ids("ScoreIds", "f", &[], &query)
        .await
        .unwrap()
        .unwrap();
    assert!(empty.is_empty());
    let missing = db
        .score_by_ids("NoSuchScoreIds", "f", &[near], &query)
        .await
        .unwrap()
        .unwrap();
    assert!(missing.is_empty(), "missing collection scores to []");
}

/// `score_by_ids_batch` is `score_by_ids` once per query vector: one list per
/// vector, in the vectors' order, each with the ids, distances (within 1e-6:
/// an adapter may compute the batch outside its engine) and metadata
/// `score_by_ids` gives that vector. Missing ids are omitted; empty ids give
/// one empty list per vector, no vectors give no lists, and a missing
/// collection answers as `score_by_ids` does (one `[]` per vector). The ids
/// span more than one 1 000-id chunk (LanceDB's `SCORE_ID_BATCH`), so a
/// single-scan override is checked across the chunk boundary; an id repeated
/// across two 20 000-id chunks is answered once by both methods, and 257
/// vectors (past the 256 per statement of pgvector, Evokoa and Turso) get 257
/// lists in order.
///
/// The order within a list is compared by id: `score_by_ids` does not
/// guarantee one (Python: "result order is unspecified"), so the per-vector
/// call and the batch need not return the same order.
pub async fn test_score_by_ids_batch(db: &dyn VectorDB) {
    db.create_collection("ScoreBatch", "f", 3).await.unwrap();
    let points: Vec<VectorPoint> = (0..1050u32)
        .map(|i| {
            // Distinct, never zero-norm (the last component is 1).
            let vector = vec![(i % 7) as f32 - 3.0, (i % 5) as f32 - 2.0, 1.0];
            VectorPoint::new(Uuid::new_v4(), vector)
                .with_metadata("dataset_id", json!(format!("ds-{}", i % 3)))
                .with_metadata("i", json!(i))
        })
        .collect();
    db.index_points("ScoreBatch", "f", &points).await.unwrap();

    // Every stored id, one twice, and one that does not exist.
    let mut ids: Vec<Uuid> = points.iter().map(|p| p.id).collect();
    ids.push(points[3].id);
    ids.push(Uuid::new_v4());
    let queries = vec![
        vec![1.0, 0.0, 0.0],
        vec![0.0, 1.0, 0.0],
        vec![-1.0, -1.0, 2.0],
    ];

    let batch = db
        .score_by_ids_batch("ScoreBatch", "f", &ids, &queries)
        .await
        .unwrap()
        .expect("this adapter implements score_by_ids_batch");
    assert_eq!(batch.len(), queries.len(), "one list per query vector");
    let by_id = |mut results: Vec<cognee_vector::SearchResult>| {
        results.sort_by_key(|r| r.id);
        results
    };
    for (index, (batch_list, query)) in batch.into_iter().zip(&queries).enumerate() {
        let single = db
            .score_by_ids("ScoreBatch", "f", &ids, query)
            .await
            .unwrap()
            .expect("this adapter implements score_by_ids");
        let (batch_list, single) = (by_id(batch_list), by_id(single));
        assert_eq!(
            batch_list.len(),
            points.len(),
            "query {index}: every stored id once, the missing one omitted"
        );
        assert_eq!(
            batch_list.iter().map(|r| r.id).collect::<Vec<_>>(),
            single.iter().map(|r| r.id).collect::<Vec<_>>(),
            "query {index}: the ids score_by_ids returns"
        );
        for (b, s) in batch_list.iter().zip(&single) {
            assert!(
                (b.distance - s.distance).abs() < 1e-6,
                "query {index}, id {}: batch {} vs score_by_ids {}",
                b.id,
                b.distance,
                s.distance
            );
            assert_eq!(b.metadata, s.metadata, "query {index}, id {}", b.id);
        }
    }

    // A known distance, so the comparison is not between two wrong answers:
    // point 3 is [0, 1, 1], at cosine distance 1 from the first query.
    let known = db
        .score_by_ids_batch("ScoreBatch", "f", &[points[3].id], &queries[..1])
        .await
        .unwrap()
        .unwrap();
    assert_eq!(known.len(), 1);
    assert_eq!(known[0].len(), 1);
    assert!((known[0][0].distance - 1.0).abs() < 1e-5, "{known:?}");
    assert_eq!(known[0][0].metadata.get("dataset_id"), Some(&json!("ds-0")));

    let empty_ids = db
        .score_by_ids_batch("ScoreBatch", "f", &[], &queries)
        .await
        .unwrap()
        .unwrap();
    assert!(
        empty_ids.len() == queries.len() && empty_ids.iter().all(Vec::is_empty),
        "empty ids give one [] per vector: {empty_ids:?}"
    );
    let no_queries = db
        .score_by_ids_batch("ScoreBatch", "f", &ids, &[])
        .await
        .unwrap()
        .unwrap();
    assert!(no_queries.is_empty(), "no query vectors give no lists");

    // An id repeated across two 20 000-id chunks (pgvector's and Evokoa's
    // `ID_BATCH`) is still answered once, by both methods.
    let mut spread: Vec<Uuid> = vec![points[0].id];
    spread.extend((0..20_000).map(|_| Uuid::new_v4()));
    spread.extend([points[0].id, points[1].id]);
    let single_spread = db
        .score_by_ids("ScoreBatch", "f", &spread, &queries[0])
        .await
        .unwrap()
        .unwrap();
    let batch_spread = db
        .score_by_ids_batch("ScoreBatch", "f", &spread, &queries[..1])
        .await
        .unwrap()
        .unwrap();
    for results in [&single_spread, &batch_spread[0]] {
        let mut found: Vec<Uuid> = results.iter().map(|r| r.id).collect();
        found.sort_unstable();
        let mut expected = vec![points[0].id, points[1].id];
        expected.sort_unstable();
        assert_eq!(found, expected, "each stored id once across id chunks");
    }

    // More vectors than one statement scores (pgvector, Evokoa and Turso put
    // at most 256 in one): every vector still gets its own list, in order.
    let many: Vec<Vec<f32>> = (0..257u32)
        .map(|i| vec![(i % 11) as f32 - 5.0, (i % 13) as f32 - 6.0, 1.0])
        .collect();
    let few = [points[3].id, points[10].id, points[500].id];
    let lists = db
        .score_by_ids_batch("ScoreBatch", "f", &few, &many)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(lists.len(), many.len(), "one list per vector past 256");
    for index in [0, 255, 256] {
        let single = by_id(
            db.score_by_ids("ScoreBatch", "f", &few, &many[index])
                .await
                .unwrap()
                .unwrap(),
        );
        let list = by_id(lists[index].clone());
        assert_eq!(
            list.iter().map(|r| r.id).collect::<Vec<_>>(),
            single.iter().map(|r| r.id).collect::<Vec<_>>(),
            "vector {index}"
        );
        for (b, s) in list.iter().zip(&single) {
            assert!(
                (b.distance - s.distance).abs() < 1e-6,
                "vector {index}, id {}: batch {} vs score_by_ids {}",
                b.id,
                b.distance,
                s.distance
            );
        }
    }

    let missing = db
        .score_by_ids_batch("NoSuchScoreBatch", "f", &[points[0].id], &queries)
        .await
        .unwrap()
        .unwrap();
    let single_missing = db
        .score_by_ids("NoSuchScoreBatch", "f", &[points[0].id], &queries[0])
        .await
        .unwrap()
        .unwrap();
    assert!(single_missing.is_empty());
    assert!(
        missing.len() == queries.len() && missing.iter().all(Vec::is_empty),
        "a missing collection answers as score_by_ids, one [] per vector: {missing:?}"
    );
}

pub async fn test_retrieve_missing_collection(db: &dyn VectorDB) {
    // Never created — must be Ok([]), not Err.
    let results = db
        .retrieve("NoSuchRetr", "nope", &[Uuid::new_v4()])
        .await
        .unwrap();
    assert!(results.is_empty(), "missing collection must retrieve to []");
}

pub async fn test_retrieve_empty_ids(db: &dyn VectorDB) {
    db.create_collection("RetrEmpty", "f", 2).await.unwrap();
    db.index_points(
        "RetrEmpty",
        "f",
        &[VectorPoint::new(Uuid::new_v4(), vec![1.0, 0.0])],
    )
    .await
    .unwrap();
    let results = db.retrieve("RetrEmpty", "f", &[]).await.unwrap();
    assert!(results.is_empty(), "empty ids must retrieve to []");
}

pub async fn test_retrieve_chunking(db: &dyn VectorDB) {
    db.create_collection("RetrChunk", "f", 2).await.unwrap();
    let ids: Vec<Uuid> = (0..101).map(|_| Uuid::new_v4()).collect();
    let points: Vec<VectorPoint> = ids
        .iter()
        .enumerate()
        .map(|(i, id)| VectorPoint::new(*id, vec![i as f32, 1.0]))
        .collect();
    db.index_points("RetrChunk", "f", &points).await.unwrap();

    // 101 ids exceeds pgvector's BATCH_SIZE (100), exercising the chunk loop.
    let results = db.retrieve("RetrChunk", "f", &ids).await.unwrap();
    let got: std::collections::HashSet<Uuid> = results.iter().map(|r| r.id).collect();
    let want: std::collections::HashSet<Uuid> = ids.iter().copied().collect();
    assert_eq!(got, want, "all 101 ids should round-trip across batches");
}

// -- upsert_raw_vectors ------------------------------------------------------

pub async fn test_upsert_raw_vectors_round_trip(db: &dyn VectorDB) {
    use std::collections::HashMap;

    let id1 = Uuid::new_v4();
    let id2 = Uuid::new_v4();

    // Create-on-absent: no prior `create_collection` call — the raw upsert must
    // self-create the collection sized from the first vector.
    let points = vec![
        VectorPoint::new(id1, vec![1.0, 0.0])
            .with_metadata("k", json!("a"))
            .with_metadata("n", json!(1)),
        VectorPoint::new(id2, vec![0.0, 1.0]).with_metadata("k", json!("b")),
    ];
    db.upsert_raw_vectors("RawUp", "vec", &points)
        .await
        .unwrap();
    assert!(
        db.has_collection("RawUp", "vec").await.unwrap(),
        "upsert_raw_vectors must self-create the collection"
    );

    let got = db.retrieve("RawUp", "vec", &[id1, id2]).await.unwrap();
    let by_id: HashMap<Uuid, _> = got.into_iter().map(|r| (r.id, r.metadata)).collect();
    assert_eq!(by_id.len(), 2, "both raw points must round-trip");
    assert_eq!(by_id[&id1].get("k"), Some(&json!("a")));
    assert_eq!(by_id[&id1].get("n"), Some(&json!(1)));
    assert_eq!(by_id[&id2].get("k"), Some(&json!("b")));

    // Full-metadata replace: re-upsert id1 with entirely different metadata (no
    // dataset-membership union — the old `n` field must be gone).
    let replace = vec![VectorPoint::new(id1, vec![0.5, 0.5]).with_metadata("k", json!("z"))];
    db.upsert_raw_vectors("RawUp", "vec", &replace)
        .await
        .unwrap();
    let got = db.retrieve("RawUp", "vec", &[id1]).await.unwrap();
    assert_eq!(got.len(), 1, "replace must not create a second row");
    assert_eq!(
        got[0].metadata.get("k"),
        Some(&json!("z")),
        "metadata must be fully replaced"
    );
    assert!(
        !got[0].metadata.contains_key("n"),
        "old metadata field must be dropped by full replace"
    );
}

pub async fn test_upsert_raw_vectors_empty_noop(db: &dyn VectorDB) {
    let empty: Vec<VectorPoint> = vec![];
    db.upsert_raw_vectors("RawEmpty", "vec", &empty)
        .await
        .unwrap();
    assert!(
        !db.has_collection("RawEmpty", "vec").await.unwrap(),
        "empty upsert_raw_vectors must be a no-op and not create a collection"
    );
}

// -- batch search -----------------------------------------------------------

pub async fn test_batch_search(db: &dyn VectorDB) {
    db.create_collection("Batch", "f", 3).await.unwrap();

    let points = vec![
        VectorPoint::new(Uuid::new_v4(), vec![1.0, 0.0, 0.0]),
        VectorPoint::new(Uuid::new_v4(), vec![0.0, 1.0, 0.0]),
    ];
    db.index_points("Batch", "f", &points).await.unwrap();

    let queries = vec![vec![1.0, 0.0, 0.0], vec![0.0, 1.0, 0.0]];
    let results = db
        .batch_search_similar("Batch", "f", &queries, 5)
        .await
        .unwrap();

    assert_eq!(results.len(), 2, "one result set per query");
    assert!(!results[0].is_empty());
    assert!(!results[1].is_empty());
    // Each query's results must map back to that query (ordinality routing) and be
    // ranked, so the nearest hit is that query's exactly-matching point.
    assert_eq!(
        results[0][0].id, points[0].id,
        "query 0 should rank its exact-match point first"
    );
    assert_eq!(
        results[1][0].id, points[1].id,
        "query 1 should rank its exact-match point first"
    );
}

// -- query width ---------------------------------------------------------------

/// Assert `result` is the [`VectorDBError::DimensionMismatch`] refusing a query
/// of width `actual` against a collection that stores `expected`.
#[track_caller]
pub fn assert_width_refused<T: std::fmt::Debug>(
    result: Result<T, VectorDBError>,
    expected: usize,
    actual: usize,
    what: &str,
) {
    match result {
        Err(VectorDBError::DimensionMismatch {
            expected: e,
            actual: a,
            ..
        }) => assert_eq!(
            (e, a),
            (expected, actual),
            "{what}: the refusal must name the stored width and the query's"
        ),
        other => panic!(
            "{what}: a {actual}-wide query against a {expected}-wide collection must be \
             refused with DimensionMismatch, got {other:?}"
        ),
    }
}

/// A query vector whose width differs from the collection's stored width is
/// an error on every search path — never a comparison of vectors of different
/// lengths, and never a silent trim or pad of the query (SDK-2076).
///
/// Port of Python's `CollectionVectorLengthMismatchError`, which
/// `query_for_collection` raises without `VECTOR_COLLECTION_DIMENSIONS` set
/// whenever the stored width differs from the query's
/// (`test_a_collection_of_another_length_than_set_is_refused`, case
/// `({}, 2, 3)`). The stored width is the collection's, so a created but
/// empty collection refuses too. Unchanged: a missing collection keeps its own
/// answer (`score_by_ids` → `[]`), and empty `ids` score to `[]` before any
/// width is consulted.
pub async fn test_query_width_mismatch_is_refused(db: &dyn VectorDB) {
    db.create_collection("Width", "f", 3).await.unwrap();
    let id = Uuid::new_v4();
    let points = vec![
        VectorPoint::new(id, vec![1.0, 0.0, 0.0]).with_metadata("belongs_to_set", json!(["s"])),
        VectorPoint::new(Uuid::new_v4(), vec![0.0, 1.0, 0.0]),
    ];
    db.index_points("Width", "f", &points).await.unwrap();

    let narrow = [1.0, 0.0];
    let wide = [1.0, 0.0, 0.0, 0.0];

    for query in [&narrow[..], &wide[..]] {
        let n = query.len();
        assert_width_refused(
            db.search_similar("Width", "f", query, 5).await,
            3,
            n,
            "search_similar",
        );
        assert_width_refused(
            db.search_similar_filtered("Width", "f", query, 5, None, "OR")
                .await,
            3,
            n,
            "search_similar_filtered without a filter",
        );
        let set = vec!["s".to_string()];
        assert_width_refused(
            db.search_similar_filtered("Width", "f", query, 5, Some(&set), "OR")
                .await,
            3,
            n,
            "search_similar_filtered with a filter",
        );
        assert_width_refused(
            db.score_by_ids("Width", "f", &[id], query).await,
            3,
            n,
            "score_by_ids",
        );
        // The mismatched query is not the first: every query is checked.
        assert_width_refused(
            db.batch_search_similar("Width", "f", &[vec![1.0, 0.0, 0.0], query.to_vec()], 5)
                .await,
            3,
            n,
            "batch_search_similar",
        );
        assert_width_refused(
            db.score_by_ids_batch("Width", "f", &[id], &[vec![1.0, 0.0, 0.0], query.to_vec()])
                .await,
            3,
            n,
            "score_by_ids_batch",
        );
    }

    // The stored width is the collection's, not its rows': an empty collection
    // refuses as well.
    db.create_collection("WidthEmpty", "f", 3).await.unwrap();
    assert_width_refused(
        db.search_similar("WidthEmpty", "f", &narrow, 5).await,
        3,
        2,
        "search_similar on an empty collection",
    );
    let set = vec!["s".to_string()];
    assert_width_refused(
        db.search_similar_filtered("WidthEmpty", "f", &narrow, 5, Some(&set), "OR")
            .await,
        3,
        2,
        "search_similar_filtered on an empty collection",
    );
    assert_width_refused(
        db.score_by_ids("WidthEmpty", "f", &[id], &narrow).await,
        3,
        2,
        "score_by_ids on an empty collection",
    );
    assert_width_refused(
        db.batch_search_similar(
            "WidthEmpty",
            "f",
            &[vec![1.0, 0.0, 0.0], narrow.to_vec()],
            5,
        )
        .await,
        3,
        2,
        "batch_search_similar on an empty collection",
    );
    assert_width_refused(
        db.score_by_ids_batch("WidthEmpty", "f", &[id], &[narrow.to_vec()])
            .await,
        3,
        2,
        "score_by_ids_batch on an empty collection",
    );

    // Unchanged answers: empty ids, and a missing collection.
    let empty = db
        .score_by_ids("Width", "f", &[], &narrow)
        .await
        .unwrap()
        .expect("this adapter implements score_by_ids");
    assert!(empty.is_empty(), "empty ids score to []");
    let missing = db
        .score_by_ids("NoSuchWidth", "f", &[id], &narrow)
        .await
        .unwrap()
        .unwrap();
    assert!(missing.is_empty(), "a missing collection scores to []");
    let empty = db
        .score_by_ids_batch("Width", "f", &[], &[narrow.to_vec()])
        .await
        .unwrap()
        .expect("this adapter implements score_by_ids_batch");
    assert!(
        empty.len() == 1 && empty[0].is_empty(),
        "empty ids score to one [] per vector: {empty:?}"
    );
    let missing = db
        .score_by_ids_batch("NoSuchWidth", "f", &[id], &[narrow.to_vec()])
        .await
        .unwrap()
        .unwrap();
    assert!(
        missing.len() == 1 && missing[0].is_empty(),
        "a missing collection scores to one [] per vector: {missing:?}"
    );

    // A query of the stored width still searches.
    let hits = db
        .search_similar("Width", "f", &[1.0, 0.0, 0.0], 5)
        .await
        .unwrap();
    assert_eq!(hits[0].id, id);
}

/// A write whose vectors all have another width than the collection stores
/// is refused with [`VectorDBError::DimensionMismatch`] (`expected` the stored
/// width, `actual` the written one), on `index_points` and on
/// `upsert_raw_vectors` into an existing collection, and writes nothing
/// (SDK-2076, Python's `CollectionVectorLengthMismatchError`). Unlike
/// [`test_dimension_validation`], every point of the batch agrees with the
/// others, so a store cannot answer by comparing the points among themselves.
/// A raw batch that does disagree with itself is Python's
/// `validate_raw_vector_points` `ValueError`, a [`VectorDBError::StorageError`].
pub async fn test_write_width_mismatch_is_refused(db: &dyn VectorDB) {
    db.create_collection("WriteWidth", "f", 3).await.unwrap();
    let kept = Uuid::new_v4();
    db.index_points(
        "WriteWidth",
        "f",
        &[VectorPoint::new(kept, vec![1.0, 0.0, 0.0])],
    )
    .await
    .unwrap();

    for width in [2usize, 4] {
        let batch: Vec<VectorPoint> = (0..2)
            .map(|i| {
                let mut vector = vec![0.0; width];
                vector[i] = 1.0;
                VectorPoint::new(Uuid::new_v4(), vector)
            })
            .collect();
        assert_width_refused(
            db.index_points("WriteWidth", "f", &batch).await,
            3,
            width,
            "index_points",
        );
        assert_width_refused(
            db.upsert_raw_vectors("WriteWidth", "f", &batch).await,
            3,
            width,
            "upsert_raw_vectors",
        );
        // The kept point's id with a vector of another width: not written
        // either.
        let mut vector = vec![0.0; width];
        vector[0] = 1.0;
        assert_width_refused(
            db.index_points("WriteWidth", "f", &[VectorPoint::new(kept, vector)])
                .await,
            3,
            width,
            "index_points over a stored id",
        );
    }

    assert_eq!(
        db.collection_size("WriteWidth", "f").await.unwrap(),
        1,
        "a refused write stores nothing"
    );
    let hits = db
        .search_similar("WriteWidth", "f", &[1.0, 0.0, 0.0], 5)
        .await
        .unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].id, kept);

    // An empty collection refuses as well: the stored width is the
    // collection's, not its rows'.
    db.create_collection("WriteWidthEmpty", "f", 3)
        .await
        .unwrap();
    assert_width_refused(
        db.index_points(
            "WriteWidthEmpty",
            "f",
            &[VectorPoint::new(Uuid::new_v4(), vec![1.0, 0.0])],
        )
        .await,
        3,
        2,
        "index_points into an empty collection",
    );
    assert_eq!(
        db.collection_size("WriteWidthEmpty", "f").await.unwrap(),
        0,
        "a refused write stores nothing"
    );

    // A raw batch that disagrees with itself is a `StorageError` with
    // Python's `validate_raw_vector_points` text, into an existing collection
    // and into a new one, which it does not create. A longest point of
    // another width than the stored one stays a `DimensionMismatch`.
    let mixed = [
        VectorPoint::new(Uuid::new_v4(), vec![1.0, 0.0, 0.0]),
        VectorPoint::new(Uuid::new_v4(), vec![1.0, 0.0]),
    ];
    for (data_type, what) in [
        ("WriteWidth", "into an existing collection"),
        ("WriteWidthMixed", "into a new collection"),
    ] {
        match db.upsert_raw_vectors(data_type, "f", &mixed).await {
            Err(VectorDBError::StorageError(message)) => assert_eq!(
                message, "Raw vector size 2 does not match expected size 3",
                "a mixed raw batch {what}"
            ),
            other => panic!("a mixed raw batch {what} must be refused, got {other:?}"),
        }
    }
    assert!(
        !db.has_collection("WriteWidthMixed", "f").await.unwrap(),
        "a refused raw write creates no collection"
    );
    assert_width_refused(
        db.upsert_raw_vectors(
            "WriteWidth",
            "f",
            &[
                VectorPoint::new(Uuid::new_v4(), vec![1.0, 0.0, 0.0, 0.0]),
                VectorPoint::new(Uuid::new_v4(), vec![1.0, 0.0, 0.0]),
            ],
        )
        .await,
        3,
        4,
        "a mixed raw batch longer than the collection",
    );
    assert_eq!(db.collection_size("WriteWidth", "f").await.unwrap(), 1);
}

// -- NUL bytes ---------------------------------------------------------------

/// A NUL byte in point metadata must never break persistence.
///
/// Cognify injects the full chunk and summary text into point metadata, so the
/// `::jsonb` cast in the pgvector upsert has the same exposure to PDF-extracted
/// `0x00` as the graph tables do. See `cognee_utils::sanitize`.
///
/// Backends differ in what they store — pgvector strips the NUL, the in-memory
/// and LanceDB adapters keep it — so this asserts the shared contract: the
/// upsert succeeds, the point comes back, and every non-NUL character survives.
pub async fn test_nul_bytes_in_metadata_are_persistable(db: &dyn VectorDB) {
    db.create_collection("NulChunk", "text", 3).await.unwrap();

    let dirty = "page 1\0page 2";
    let id = Uuid::new_v4();
    let point = VectorPoint::new(id, vec![1.0, 0.0, 0.0])
        .with_metadata("text", json!(dirty))
        .with_metadata("nested", json!({"inner": ["a\0b"]}));

    db.index_points("NulChunk", "text", &[point]).await.unwrap();

    let fetched = db.retrieve("NulChunk", "text", &[id]).await.unwrap();
    assert_eq!(fetched.len(), 1, "the point must be retrievable");

    let strip = |s: &str| s.replace('\0', "");
    let text = fetched[0]
        .metadata
        .get("text")
        .and_then(|v| v.as_str())
        .expect("the `text` metadata key must survive the round trip");
    assert_eq!(
        strip(text),
        strip(dirty),
        "every non-NUL character of the chunk text must survive"
    );
}
