//! Two-lane orchestration for the hybrid chunk retriever.
//!
//! Port of `cognee/modules/retrieval/hybrid/chunks.py`. Fans a query out to the
//! vector `DocumentChunk_text` / `TextSummary_text` lanes, merges them into
//! chunk↔summary pairs, ranks with RRF, backfills source chunks and summary
//! text, and returns the top chunks plus a `chunk_id -> summary_text` map.
//!
//! It **receives** an already-computed `query_vector` (the retriever embeds
//! the query once and passes it down), so there is no embedding call here. The
//! truth-subspace inputs (`use_truth_weight`, the query's truth coordinates,
//! per-chunk truth state and the live epoch) are passed through to ranking.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use cognee_graph::NodeTruthState;
use cognee_vector::{VectorDB, VectorDBResult};
use uuid::Uuid;

use crate::retrievers::context_items::{search_node_filtered, search_results_to_context};
use crate::retrievers::hybrid::pairs::{
    ChunkSummaryPair, attach_source_chunks, chunk_summary_pairs, source_chunk_ids_to_load,
    summary_id_for_chunk, summary_text_by_chunk_id,
};
use crate::retrievers::hybrid::ranking::{ChunkLaneFusion, rank_chunk_summary_pairs_personalized};
use crate::types::{SearchError, SearchItem};
use crate::utils::results::{display_value, payload_matches_node_filter, result_id};

const DOCUMENT_CHUNK_TYPE: &str = "DocumentChunk";
pub(crate) use cognee_models::DLT_ROW_TYPE;
const TEXT_SUMMARY_TYPE: &str = "TextSummary";
const TEXT_FIELD: &str = "text";

const DOCUMENT_CHUNK_COLLECTION: (&str, &str) = (DOCUMENT_CHUNK_TYPE, TEXT_FIELD);
const DLT_ROW_COLLECTION: (&str, &str) = (DLT_ROW_TYPE, TEXT_FIELD);

/// Result of a hybrid chunk retrieval: the ranked chunks and their paired
/// summaries keyed by chunk id.
pub(crate) struct HybridChunksResult {
    pub chunks: Vec<SearchItem>,
    pub chunk_summaries: HashMap<String, String>,
}

/// Whether the `DocumentChunk_text` collection the chunk lane reads exists.
pub(crate) async fn has_chunk_collection(vector_db: &dyn VectorDB) -> VectorDBResult<bool> {
    vector_db
        .has_collection(DOCUMENT_CHUNK_TYPE, TEXT_FIELD)
        .await
}

/// Whether cognify's DLT row producer has populated this dataset (it indexes
/// rows into `DltRow_text`, not `DocumentChunk_text`).
///
/// This is deliberately the single capability check shared by the chunk and
/// entity lanes. The row collection is the producer contract's marker; the
/// other DLT collections are optional channels and retain their ordinary
/// missing-collection fail-open behaviour.
pub(crate) async fn has_dlt_rows(vector_db: &dyn VectorDB) -> VectorDBResult<bool> {
    vector_db.has_collection(DLT_ROW_TYPE, TEXT_FIELD).await
}

/// The chunk collections enabled for one hybrid fetch.
pub(crate) fn chunk_collections(include_dlt_rows: bool) -> &'static [(&'static str, &'static str)] {
    if include_dlt_rows {
        &[DOCUMENT_CHUNK_COLLECTION, DLT_ROW_COLLECTION]
    } else {
        &[DOCUMENT_CHUNK_COLLECTION]
    }
}

/// Candidate limit for the `TextSummary_text` lane.
///
/// Port of `summary_candidate_limit` (`chunks.py:106-109`). Python's `None`
/// branch clamps to `max(0, chunks_top_k)`; Rust's `usize` makes that a no-op,
/// so this is just `text_summaries_top_k.unwrap_or(chunks_top_k)`.
pub(crate) fn summary_candidate_limit(
    chunks_top_k: usize,
    text_summaries_top_k: Option<usize>,
) -> usize {
    text_summaries_top_k.unwrap_or(chunks_top_k)
}

/// Similarity-search a vector collection, guarding a missing collection and
/// applying the node-set filter through the vector engine (finding F9).
///
/// Port of `search_collection` (`chunks.py:143-175`). Python threads `node_name`
/// into `vector_engine.search(...)`, which filters **server-side then limits**
/// (`filter-then-limit`): the engine only counts in-set rows toward `limit`, so
/// every returned row is in-set and no valid in-set row is ever crowded out by
/// higher-similarity out-of-set rows. Rust now mirrors this by threading
/// `node_name`/`operator` into [`VectorDB::search_similar_filtered`], so the
/// filter is applied inside the adapter rather than after an over-fetch here.
///
/// A missing collection is an empty channel, never an error: Python catches
/// `CollectionNotFoundError` and returns `[]` for every lane (`chunks.py:140-142`).
///
/// # Recall parity
///
/// The in-memory adapters (`BruteForceVectorDB`, `MockVectorDB`) and the
/// pgvector adapter override `search_similar_filtered` with an **exact**
/// server-side filter-then-limit at any collection size. The default trait
/// fallback (used by the LanceDB adapter, whose `metadata` is an opaque JSON
/// string it cannot predicate on) keeps a bounded limit-then-filter that is
/// exact for collections at or below `NODE_FILTER_RECALL_FETCH_CAP` and only
/// approximate above it. See [`VectorDB::search_similar_filtered`] for the full
/// per-backend recall discussion.
///
/// When `node_name` is `None`/empty the call is byte-identical to the previous
/// plain `search_similar` + `search_results_to_context` path.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn search_collection(
    vector_db: &dyn VectorDB,
    data_type: &str,
    field: &str,
    query_vector: &[f32],
    limit: usize,
    node_name: Option<&[String]>,
    node_name_filter_operator: &str,
) -> Result<Vec<SearchItem>, SearchError> {
    if limit == 0 {
        return Ok(vec![]);
    }

    if !vector_db.has_collection(data_type, field).await? {
        tracing::debug!("{data_type}_{field} collection not found; using empty channel");
        return Ok(vec![]);
    }

    // Server-side filter-then-limit: the adapter drops out-of-set rows before
    // applying `limit`, so in-set rows are never crowded out.
    search_node_filtered(
        vector_db,
        data_type,
        field,
        query_vector,
        limit,
        node_name,
        node_name_filter_operator,
    )
    .await
}

/// Search several collections in the same embedding space and merge them by
/// score, preserving each collection's rank for ties and emitting each node at
/// most once. `known_existing` avoids repeating the shared `DltRow_text`
/// capability check.
pub(crate) async fn search_collections(
    vector_db: &Arc<dyn VectorDB>,
    collections: &[(&str, &str)],
    known_existing: Option<(&str, &str)>,
    query_vector: &[f32],
    limit: usize,
    node_name: Option<&[String]>,
    node_name_filter_operator: &str,
) -> Result<Vec<SearchItem>, SearchError> {
    if limit == 0 {
        return Ok(vec![]);
    }

    let mut hits = Vec::new();
    for &(data_type, field) in collections {
        let mut channel = if known_existing == Some((data_type, field)) {
            search_node_filtered(
                vector_db.as_ref(),
                data_type,
                field,
                query_vector,
                limit,
                node_name,
                node_name_filter_operator,
            )
            .await?
        } else {
            search_collection(
                vector_db.as_ref(),
                data_type,
                field,
                query_vector,
                limit,
                node_name,
                node_name_filter_operator,
            )
            .await?
        };
        hits.append(&mut channel);
    }

    // Global merge across the collection-local top-k lists, as Python's
    // `merge_scored`: the score is the raw vector distance, so lower first, and
    // a hit without a finite score sorts last (stable, so ties keep the
    // collection order).
    let sortable_score = |score: Option<f32>| {
        score
            .filter(|value| value.is_finite())
            .unwrap_or(f32::INFINITY)
    };
    hits.sort_by(|left, right| sortable_score(left.score).total_cmp(&sortable_score(right.score)));
    let mut seen = HashSet::new();
    hits.retain(|hit| {
        let Some(id) = result_id(hit) else {
            return true;
        };
        seen.insert(id)
    });
    hits.truncate(limit);
    Ok(hits)
}

/// Fetch `DocumentChunk_text` rows by id for summary-only pairs, dropping any
/// that fail the node filter.
///
/// Port of `load_source_chunks_for_summaries` (`chunks.py:178-209`) using the
/// batched retrieve-by-ids call.
async fn load_source_chunks_for_summaries(
    vector_db: &Arc<dyn VectorDB>,
    chunk_ids: &[String],
    node_name: Option<&[String]>,
    node_name_filter_operator: &str,
) -> Result<Vec<SearchItem>, SearchError> {
    let uuids: Vec<Uuid> = chunk_ids
        .iter()
        .filter_map(|id| Uuid::parse_str(id).ok())
        .collect();
    let results = vector_db
        .retrieve(DOCUMENT_CHUNK_TYPE, TEXT_FIELD, &uuids)
        .await?;
    let items = search_results_to_context(results)?;

    let found: HashSet<String> = items.iter().filter_map(result_id).collect();
    let missing: Vec<&String> = chunk_ids.iter().filter(|id| !found.contains(*id)).collect();
    if !missing.is_empty() {
        tracing::warn!(
            ?missing,
            "TextSummary_text hit referenced missing DocumentChunk_text row(s)"
        );
    }

    let mut source_chunks = Vec::new();
    let mut filtered_ids = Vec::new();
    for item in items {
        if payload_matches_node_filter(&item.payload, node_name, node_name_filter_operator) {
            source_chunks.push(item);
        } else if let Some(id) = result_id(&item) {
            filtered_ids.push(id);
        }
    }
    if !filtered_ids.is_empty() {
        tracing::warn!(
            ?filtered_ids,
            "TextSummary_text source chunk failed node filter"
        );
    }
    Ok(source_chunks)
}

/// Backfill `summary_text` onto the ranked pairs by batch-fetching
/// `TextSummary_text` rows.
///
/// Port of `load_summary_text_for_ranked_pairs` (`chunks.py:212-280`). A missing
/// `TextSummary_text` collection is tolerated (`has_collection` guard, mirroring
/// Python's `CollectionNotFoundError` early-return).
async fn load_summary_text_for_ranked_pairs(
    vector_db: &Arc<dyn VectorDB>,
    ranked_pairs: &mut [ChunkSummaryPair],
    node_name: Option<&[String]>,
    node_name_filter_operator: &str,
) -> Result<(), SearchError> {
    let mut summary_uuids: Vec<Uuid> = Vec::new();
    for pair in ranked_pairs.iter_mut() {
        if pair.summary_text.is_some() {
            continue;
        }
        let Some(chunk_id) = pair.chunk_id.clone().filter(|id| !id.is_empty()) else {
            continue;
        };
        let Some(summary_id) = pair
            .summary_id
            .clone()
            .or_else(|| summary_id_for_chunk(&chunk_id))
        else {
            tracing::debug!(%chunk_id, "Cannot fetch paired TextSummary for non-UUID chunk id");
            continue;
        };
        if let Ok(uuid) = Uuid::parse_str(&summary_id) {
            summary_uuids.push(uuid);
        }
        pair.summary_id = Some(summary_id);
    }

    if summary_uuids.is_empty() {
        return Ok(());
    }

    if !vector_db
        .has_collection(TEXT_SUMMARY_TYPE, TEXT_FIELD)
        .await?
    {
        tracing::warn!("TextSummary_text collection missing while loading chunk summaries");
        return Ok(());
    }

    let results = vector_db
        .retrieve(TEXT_SUMMARY_TYPE, TEXT_FIELD, &summary_uuids)
        .await?;
    let items = search_results_to_context(results)?;
    let mut summaries_by_id: HashMap<String, SearchItem> = HashMap::new();
    for item in items {
        if let Some(id) = result_id(&item) {
            summaries_by_id.insert(id, item);
        }
    }

    for pair in ranked_pairs.iter_mut() {
        let (Some(chunk_id), Some(summary_id)) = (pair.chunk_id.clone(), pair.summary_id.clone())
        else {
            continue;
        };
        if chunk_id.is_empty() || summary_id.is_empty() {
            continue;
        }

        let Some(summary) = summaries_by_id.get(&summary_id) else {
            // Summaries are optional enrichment. This is the normal path for
            // DLT rows and for document chunks whose producer emitted no
            // TextSummary row, matching Python's silent skip.
            continue;
        };

        let Some(summary_text) = summary.payload.get("text").and_then(display_value) else {
            tracing::warn!(%chunk_id, %summary_id, "Paired TextSummary_text row has no text");
            continue;
        };

        if !payload_matches_node_filter(&summary.payload, node_name, node_name_filter_operator) {
            tracing::warn!(%chunk_id, %summary_id, "Paired TextSummary_text row failed node filter");
            continue;
        }

        pair.summary_text = Some(summary_text);
    }

    Ok(())
}

/// Retrieve, merge, and rank hybrid chunks for `query`.
///
/// Port of `retrieve_hybrid_chunks` (`chunks.py:23-98`). Runs the two vector
/// lanes concurrently (a missing collection is an empty channel, as in
/// Python), builds pairs, backfills source chunks for summary-only pairs,
/// ranks, backfills summary text on the **ranked** pairs, and returns the top
/// chunks plus their summaries.
#[allow(clippy::too_many_arguments)]
#[cfg(test)]
pub(crate) async fn retrieve_hybrid_chunks(
    vector_db: &Arc<dyn VectorDB>,
    chunks_top_k: usize,
    text_summaries_top_k: Option<usize>,
    node_name: Option<&[String]>,
    node_name_filter_operator: &str,
    fusion: ChunkLaneFusion,
    use_importance_weight: bool,
    query_vector: &[f32],
    include_dlt_rows: bool,
    use_truth_weight: bool,
    q_coords: Option<&[f64]>,
    truth_state_by_id: Option<&HashMap<String, NodeTruthState>>,
    current_truth_epoch: Option<i64>,
) -> Result<HybridChunksResult, SearchError> {
    retrieve_hybrid_chunks_personalized(
        vector_db,
        chunks_top_k,
        text_summaries_top_k,
        node_name,
        node_name_filter_operator,
        fusion,
        use_importance_weight,
        query_vector,
        include_dlt_rows,
        use_truth_weight,
        q_coords,
        truth_state_by_id,
        current_truth_epoch,
        None,
        0.0,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn retrieve_hybrid_chunks_personalized(
    vector_db: &Arc<dyn VectorDB>,
    chunks_top_k: usize,
    text_summaries_top_k: Option<usize>,
    node_name: Option<&[String]>,
    node_name_filter_operator: &str,
    fusion: ChunkLaneFusion,
    use_importance_weight: bool,
    query_vector: &[f32],
    include_dlt_rows: bool,
    use_truth_weight: bool,
    q_coords: Option<&[f64]>,
    truth_state_by_id: Option<&HashMap<String, NodeTruthState>>,
    current_truth_epoch: Option<i64>,
    personal_weights: Option<&HashMap<String, f64>>,
    personal_influence: f64,
) -> Result<HybridChunksResult, SearchError> {
    let candidate_limit = chunks_top_k.saturating_mul(2);
    let summary_limit = summary_candidate_limit(chunks_top_k, text_summaries_top_k);

    let vector_future = search_collections(
        vector_db,
        chunk_collections(include_dlt_rows),
        include_dlt_rows.then_some(DLT_ROW_COLLECTION),
        query_vector,
        candidate_limit,
        node_name,
        node_name_filter_operator,
    );
    let summary_future = search_collection(
        vector_db.as_ref(),
        TEXT_SUMMARY_TYPE,
        TEXT_FIELD,
        query_vector,
        summary_limit,
        node_name,
        node_name_filter_operator,
    );

    let (vector_result, summary_result) = tokio::join!(vector_future, summary_future);
    let vector_chunks = vector_result?;
    let summary_hits = summary_result?;

    let mut pairs = chunk_summary_pairs(
        &vector_chunks,
        &summary_hits,
        node_name,
        node_name_filter_operator,
    );

    let missing_source_chunk_ids = source_chunk_ids_to_load(&pairs);
    if !missing_source_chunk_ids.is_empty() {
        let source_chunks = load_source_chunks_for_summaries(
            vector_db,
            &missing_source_chunk_ids,
            node_name,
            node_name_filter_operator,
        )
        .await?;
        attach_source_chunks(&mut pairs, &source_chunks);
    }

    let mut ranked_pairs = rank_chunk_summary_pairs_personalized(
        pairs,
        chunks_top_k,
        fusion,
        use_importance_weight,
        use_truth_weight,
        q_coords,
        truth_state_by_id,
        current_truth_epoch,
        personal_weights,
        personal_influence,
    );
    if summary_limit > 0 {
        load_summary_text_for_ranked_pairs(
            vector_db,
            &mut ranked_pairs,
            node_name,
            node_name_filter_operator,
        )
        .await?;
    }

    let chunk_summaries = summary_text_by_chunk_id(&ranked_pairs);
    let chunks = ranked_pairs
        .into_iter()
        .filter_map(|pair| pair.chunk)
        .collect();

    Ok(HybridChunksResult {
        chunks,
        chunk_summaries,
    })
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code — panics are acceptable failures"
)]
mod tests {
    use std::sync::Arc;

    use cognee_vector::{MockVectorDB, VectorDB, VectorPoint};
    use serde_json::json;
    use uuid::Uuid;

    use super::*;

    fn dyn_vector(db: MockVectorDB) -> Arc<dyn VectorDB> {
        Arc::new(db)
    }

    /// Index a DocumentChunk_text vector point.
    async fn index_chunk(
        db: &MockVectorDB,
        id: Uuid,
        text: &str,
        belongs_to_set: Option<Vec<&str>>,
        vector: Vec<f32>,
    ) {
        let mut point = VectorPoint::new(id, vector)
            .with_metadata("id", json!(id.to_string()))
            .with_metadata("text", json!(text));
        if let Some(sets) = belongs_to_set {
            point = point.with_metadata("belongs_to_set", json!(sets));
        }
        db.index_points(DOCUMENT_CHUNK_TYPE, TEXT_FIELD, &[point])
            .await
            .unwrap();
    }

    /// Index a TextSummary_text vector point.
    async fn index_summary(
        db: &MockVectorDB,
        id: Uuid,
        text: &str,
        source_chunk_id: Uuid,
        vector: Vec<f32>,
    ) {
        let point = VectorPoint::new(id, vector)
            .with_metadata("id", json!(id.to_string()))
            .with_metadata("text", json!(text))
            .with_metadata("source_chunk_id", json!(source_chunk_id.to_string()));
        db.index_points(TEXT_SUMMARY_TYPE, TEXT_FIELD, &[point])
            .await
            .unwrap();
    }

    /// Index a TextSummary_text vector point carrying a `belongs_to_set` tag.
    async fn index_summary_with_set(
        db: &MockVectorDB,
        id: Uuid,
        text: &str,
        source_chunk_id: Uuid,
        belongs_to_set: Vec<&str>,
        vector: Vec<f32>,
    ) {
        let point = VectorPoint::new(id, vector)
            .with_metadata("id", json!(id.to_string()))
            .with_metadata("text", json!(text))
            .with_metadata("source_chunk_id", json!(source_chunk_id.to_string()))
            .with_metadata("belongs_to_set", json!(belongs_to_set));
        db.index_points(TEXT_SUMMARY_TYPE, TEXT_FIELD, &[point])
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn missing_document_chunk_collection_is_an_empty_channel() {
        let vector_db = dyn_vector(MockVectorDB::new());

        let result = retrieve_hybrid_chunks(
            &vector_db,
            3,
            None,
            None,
            "OR",
            ChunkLaneFusion::default(),
            false,
            &[1.0, 0.0],
            false,
            false,
            None,
            None,
            None,
        )
        .await
        .unwrap();

        // Python catches `CollectionNotFoundError` on every lane (`chunks.py:140-142`).
        assert!(result.chunks.is_empty());
        assert!(result.chunk_summaries.is_empty());
    }

    #[tokio::test]
    async fn missing_text_summary_collection_is_tolerated() {
        let db = MockVectorDB::new();
        db.create_collection(DOCUMENT_CHUNK_TYPE, TEXT_FIELD, 2)
            .await
            .unwrap();
        let chunk_id = Uuid::new_v4();
        index_chunk(&db, chunk_id, "rust ownership model", None, vec![1.0, 0.0]).await;
        let vector_db = dyn_vector(db);

        let result = retrieve_hybrid_chunks(
            &vector_db,
            3,
            None,
            None,
            "OR",
            ChunkLaneFusion::default(),
            false,
            &[1.0, 0.0],
            false,
            false,
            None,
            None,
            None,
        )
        .await
        .unwrap();

        assert_eq!(result.chunks.len(), 1);
        assert!(result.chunk_summaries.is_empty());
    }

    #[tokio::test]
    async fn dlt_rows_join_chunk_lane_only_when_contract_marker_exists() {
        let db = MockVectorDB::new();
        db.create_collection(DOCUMENT_CHUNK_TYPE, TEXT_FIELD, 2)
            .await
            .unwrap();
        db.create_collection(DLT_ROW_TYPE, TEXT_FIELD, 2)
            .await
            .unwrap();
        let document_id = Uuid::new_v4();
        let row_id = Uuid::new_v4();
        index_chunk(
            &db,
            document_id,
            "ordinary document",
            Some(vec!["sales"]),
            vec![0.8, 0.2],
        )
        .await;
        let row = VectorPoint::new(row_id, vec![1.0, 0.0])
            .with_metadata("id", json!(row_id.to_string()))
            .with_metadata("text", json!("orders:42 status=paid"))
            .with_metadata("belongs_to_set", json!(["sales"]));
        db.index_points(DLT_ROW_TYPE, TEXT_FIELD, &[row])
            .await
            .unwrap();
        let vector_db = dyn_vector(db);

        assert!(has_dlt_rows(vector_db.as_ref()).await.unwrap());
        let baseline = retrieve_hybrid_chunks(
            &vector_db,
            2,
            Some(0),
            None,
            "OR",
            ChunkLaneFusion::default(),
            false,
            &[1.0, 0.0],
            false,
            false,
            None,
            None,
            None,
        )
        .await
        .unwrap();
        assert_eq!(baseline.chunks.len(), 1);
        assert_eq!(
            result_id(&baseline.chunks[0]),
            Some(document_id.to_string())
        );

        let with_dlt = retrieve_hybrid_chunks(
            &vector_db,
            2,
            Some(0),
            Some(&["sales".to_string()]),
            "OR",
            ChunkLaneFusion::default(),
            false,
            &[1.0, 0.0],
            true,
            false,
            None,
            None,
            None,
        )
        .await
        .unwrap();
        let ids: Vec<String> = with_dlt.chunks.iter().filter_map(result_id).collect();
        assert_eq!(ids, [row_id.to_string(), document_id.to_string()]);
        assert!(with_dlt.chunk_summaries.is_empty());
    }

    #[tokio::test]
    async fn multi_collection_merge_deduplicates_by_node_and_keeps_best_rank() {
        let db = MockVectorDB::new();
        for data_type in [DOCUMENT_CHUNK_TYPE, DLT_ROW_TYPE] {
            db.create_collection(data_type, TEXT_FIELD, 2)
                .await
                .unwrap();
        }
        let duplicate = Uuid::new_v4();
        let row_only = Uuid::new_v4();
        index_chunk(&db, duplicate, "document copy", None, vec![0.5, 0.5]).await;
        for (id, text, vector) in [
            (duplicate, "row copy", vec![1.0, 0.0]),
            (row_only, "row only", vec![0.9, 0.1]),
        ] {
            db.index_points(
                DLT_ROW_TYPE,
                TEXT_FIELD,
                &[VectorPoint::new(id, vector)
                    .with_metadata("id", json!(id.to_string()))
                    .with_metadata("text", json!(text))],
            )
            .await
            .unwrap();
        }

        let hits = search_collections(
            &dyn_vector(db),
            chunk_collections(true),
            Some(DLT_ROW_COLLECTION),
            &[1.0, 0.0],
            3,
            None,
            "OR",
        )
        .await
        .unwrap();
        assert_eq!(hits.len(), 2);
        assert_eq!(result_id(&hits[0]), Some(duplicate.to_string()));
        assert_eq!(hits[0].payload["text"], json!("row copy"));
        assert_eq!(result_id(&hits[1]), Some(row_only.to_string()));
    }

    #[tokio::test]
    async fn multi_collection_merge_preserves_channel_order_for_score_ties() {
        let db = MockVectorDB::new();
        for data_type in [DOCUMENT_CHUNK_TYPE, DLT_ROW_TYPE] {
            db.create_collection(data_type, TEXT_FIELD, 2)
                .await
                .unwrap();
        }
        let document = Uuid::new_v4();
        let row = Uuid::new_v4();
        index_chunk(&db, document, "document", None, vec![1.0, 0.0]).await;
        db.index_points(
            DLT_ROW_TYPE,
            TEXT_FIELD,
            &[VectorPoint::new(row, vec![1.0, 0.0])
                .with_metadata("id", json!(row.to_string()))
                .with_metadata("text", json!("row"))],
        )
        .await
        .unwrap();

        let hits = search_collections(
            &dyn_vector(db),
            chunk_collections(true),
            Some(DLT_ROW_COLLECTION),
            &[1.0, 0.0],
            2,
            None,
            "OR",
        )
        .await
        .unwrap();

        // Python's merge is a stable score sort. The ordinary chunk channel
        // is first in `chunk_collections`, so it wins an exact cross-channel
        // tie; distances are compared as is, lower first.
        assert_eq!(
            hits.iter().filter_map(result_id).collect::<Vec<_>>(),
            [document.to_string(), row.to_string()]
        );
    }

    #[tokio::test]
    async fn node_name_filter_drops_non_matching_vector_hits() {
        let db = MockVectorDB::new();
        db.create_collection(DOCUMENT_CHUNK_TYPE, TEXT_FIELD, 2)
            .await
            .unwrap();
        let keep_a = Uuid::new_v4();
        let keep_b = Uuid::new_v4();
        let drop_c = Uuid::new_v4();
        index_chunk(&db, keep_a, "text a", Some(vec!["keep"]), vec![1.0, 0.0]).await;
        index_chunk(&db, keep_b, "text b", Some(vec!["keep"]), vec![1.0, 0.0]).await;
        index_chunk(&db, drop_c, "text c", Some(vec!["drop"]), vec![1.0, 0.0]).await;
        let vector_db = dyn_vector(db);

        let node_name = vec!["keep".to_string()];
        let result = retrieve_hybrid_chunks(
            &vector_db,
            3,
            None,
            Some(&node_name),
            "OR",
            ChunkLaneFusion::default(),
            false,
            &[1.0, 0.0],
            false,
            false,
            None,
            None,
            None,
        )
        .await
        .unwrap();

        assert_eq!(result.chunks.len(), 2);
        for chunk in &result.chunks {
            let sets = chunk.payload.get("belongs_to_set").unwrap();
            assert_eq!(sets, &json!(["keep"]));
        }
    }

    #[tokio::test]
    async fn node_filter_keeps_in_set_chunks_outranked_by_many_out_of_set() {
        // Regression for finding F9: 300 out-of-set chunks outrank the 2 in-set
        // chunks by pure similarity. With chunks_top_k = 2 the candidate limit
        // is 4, so the old limit-then-filter (fetch a small window, then drop
        // out-of-set rows) would exhaust its window entirely on out-of-set rows
        // and return zero in-set chunks. MockVectorDB now filters server-side
        // (filter-then-limit) via `search_similar_filtered`, so both in-set
        // chunks survive regardless of how many out-of-set rows outrank them —
        // deliberately far more than any client-side over-fetch cap would cover.
        let db = MockVectorDB::new();
        db.create_collection(DOCUMENT_CHUNK_TYPE, TEXT_FIELD, 2)
            .await
            .unwrap();

        // 300 out-of-set chunks, maximally aligned with the query [1, 0].
        for i in 0..300 {
            index_chunk(
                &db,
                Uuid::new_v4(),
                &format!("out of set {i}"),
                Some(vec!["drop"]),
                vec![1.0, 0.0],
            )
            .await;
        }
        // 2 in-set chunks, slightly less aligned so they rank strictly below
        // every out-of-set chunk.
        let keep_a = Uuid::new_v4();
        let keep_b = Uuid::new_v4();
        index_chunk(&db, keep_a, "in set a", Some(vec!["keep"]), vec![0.8, 0.6]).await;
        index_chunk(&db, keep_b, "in set b", Some(vec!["keep"]), vec![0.8, 0.6]).await;

        let vector_db = dyn_vector(db);

        let node_name = vec!["keep".to_string()];
        let result = retrieve_hybrid_chunks(
            &vector_db,
            2,
            None,
            Some(&node_name),
            "OR",
            ChunkLaneFusion::default(),
            false,
            &[1.0, 0.0],
            false,
            false,
            None,
            None,
            None,
        )
        .await
        .unwrap();

        assert_eq!(result.chunks.len(), 2, "both in-set chunks must survive");
        for chunk in &result.chunks {
            let sets = chunk.payload.get("belongs_to_set").unwrap();
            assert_eq!(sets, &json!(["keep"]));
        }
    }

    #[tokio::test]
    async fn summary_only_hit_triggers_source_chunk_backfill() {
        // chunks_top_k = 2 -> candidate_limit = 4. Five filler chunks aligned
        // with the query push the orthogonal source chunk C out of the vector
        // lane's top-4, so C only reaches the pipeline via the summary hit's
        // source_chunk_id and must be backfilled by retrieve-by-id.
        //
        // Pinned to rank-only fusion, which this fixture was built for: the
        // five fillers are *exact* matches for the query, and under the default
        // relative-score fusion an orthogonal chunk whose only merit is a
        // summary hit rightly does not outrank two of them. The default's own
        // behaviour on a backfilled pair is
        // `a_backfilled_summary_only_chunk_still_ranks_under_relative_score`.
        let db = MockVectorDB::new();
        db.create_collection(DOCUMENT_CHUNK_TYPE, TEXT_FIELD, 2)
            .await
            .unwrap();
        db.create_collection(TEXT_SUMMARY_TYPE, TEXT_FIELD, 2)
            .await
            .unwrap();

        for i in 0..5 {
            index_chunk(
                &db,
                Uuid::new_v4(),
                &format!("filler {i}"),
                None,
                vec![1.0, 0.0],
            )
            .await;
        }
        // Source chunk C: orthogonal to the query so it is not a direct hit.
        let chunk_c = Uuid::new_v4();
        index_chunk(
            &db,
            chunk_c,
            "backfilled source chunk",
            None,
            vec![0.0, 1.0],
        )
        .await;
        // Summary references C and is aligned with the query.
        let summary_id = Uuid::new_v5(&chunk_c, b"TextSummary");
        index_summary(
            &db,
            summary_id,
            "the paired summary",
            chunk_c,
            vec![1.0, 0.0],
        )
        .await;

        let vector_db = dyn_vector(db);

        let result = retrieve_hybrid_chunks(
            &vector_db,
            2,
            None,
            None,
            "OR",
            ChunkLaneFusion::ReciprocalRank,
            false,
            &[1.0, 0.0],
            false,
            false,
            None,
            None,
            None,
        )
        .await
        .unwrap();

        // C was backfilled and survived ranking; its summary is attached.
        let chunk_c_str = chunk_c.to_string();
        assert!(
            result
                .chunks
                .iter()
                .any(|c| c.payload.get("id") == Some(&json!(chunk_c_str))),
            "backfilled source chunk should appear in ranked chunks"
        );
        assert_eq!(
            result.chunk_summaries.get(&chunk_c_str).map(String::as_str),
            Some("the paired summary")
        );
    }

    /// The default fusion's side of the same mechanism. A pair the chunk lane
    /// never returned scores nothing from it, so a backfilled summary-only
    /// chunk carries exactly `summary_lane_weight` when its summary is the
    /// summary lane's best hit — enough to pass every chunk-lane hit scoring
    /// below three quarters of that lane's own spread, and no more.
    #[tokio::test]
    async fn a_backfilled_summary_only_chunk_still_ranks_under_relative_score() {
        let db = MockVectorDB::new();
        db.create_collection(DOCUMENT_CHUNK_TYPE, TEXT_FIELD, 2)
            .await
            .unwrap();
        db.create_collection(TEXT_SUMMARY_TYPE, TEXT_FIELD, 2)
            .await
            .unwrap();

        // One exact match for the query and three that fall away fast, so the
        // chunk lane's runner-up normalises well under 0.75.
        for vector in [
            vec![1.0, 0.0],
            vec![1.0, 2.29],
            vec![1.0, 3.18],
            vec![1.0, 4.90],
        ] {
            index_chunk(&db, Uuid::new_v4(), "filler", None, vector).await;
        }
        // chunks_top_k = 2 -> candidate_limit = 4, so the orthogonal source
        // chunk never enters the chunk lane and can only be backfilled.
        let chunk_c = Uuid::new_v4();
        index_chunk(
            &db,
            chunk_c,
            "backfilled source chunk",
            None,
            vec![0.0, 1.0],
        )
        .await;
        index_summary(
            &db,
            Uuid::new_v5(&chunk_c, b"TextSummary"),
            "the paired summary",
            chunk_c,
            vec![1.0, 0.0],
        )
        .await;

        let result = retrieve_hybrid_chunks(
            &dyn_vector(db),
            2,
            None,
            None,
            "OR",
            ChunkLaneFusion::default(),
            false,
            &[1.0, 0.0],
            false,
            false,
            None,
            None,
            None,
        )
        .await
        .unwrap();

        let chunk_c_str = chunk_c.to_string();
        assert_eq!(result.chunks.len(), 2);
        assert_eq!(
            result.chunks[1].payload.get("id"),
            Some(&json!(chunk_c_str)),
            "the backfilled chunk should rank second, behind the exact match"
        );
        assert_eq!(
            result.chunk_summaries.get(&chunk_c_str).map(String::as_str),
            Some("the paired summary")
        );
    }

    #[tokio::test]
    async fn chunk_summaries_reflect_ranked_pairs_only() {
        // chunks_top_k = 1 -> limit = 1: only the single top-ranked pair's
        // summary is reported, not every candidate summary.
        let db = MockVectorDB::new();
        db.create_collection(DOCUMENT_CHUNK_TYPE, TEXT_FIELD, 2)
            .await
            .unwrap();
        db.create_collection(TEXT_SUMMARY_TYPE, TEXT_FIELD, 2)
            .await
            .unwrap();

        // A strong direct chunk hit that will win the single slot.
        let winner = Uuid::new_v4();
        index_chunk(&db, winner, "winning chunk", None, vec![1.0, 0.0]).await;
        let winner_summary = Uuid::new_v5(&winner, b"TextSummary");
        index_summary(
            &db,
            winner_summary,
            "winner summary",
            winner,
            vec![1.0, 0.0],
        )
        .await;

        // A weaker summary-only candidate that should be truncated away.
        let loser = Uuid::new_v4();
        index_chunk(&db, loser, "loser chunk", None, vec![0.0, 1.0]).await;
        let loser_summary = Uuid::new_v5(&loser, b"TextSummary");
        index_summary(&db, loser_summary, "loser summary", loser, vec![0.2, 1.0]).await;

        let vector_db = dyn_vector(db);

        let result = retrieve_hybrid_chunks(
            &vector_db,
            1,
            None,
            None,
            "OR",
            ChunkLaneFusion::default(),
            false,
            &[1.0, 0.0],
            false,
            false,
            None,
            None,
            None,
        )
        .await
        .unwrap();

        assert_eq!(result.chunks.len(), 1);
        assert_eq!(result.chunk_summaries.len(), 1);
        assert_eq!(
            result
                .chunk_summaries
                .get(&winner.to_string())
                .map(String::as_str),
            Some("winner summary")
        );
        assert!(!result.chunk_summaries.contains_key(&loser.to_string()));
    }

    #[test]
    fn summary_candidate_limit_honors_explicit_and_default() {
        // `None` defaults to `chunks_top_k`; an explicit value (including 0) is
        // used verbatim. Port of `summary_candidate_limit` (chunks.py:106-109).
        assert_eq!(summary_candidate_limit(3, None), 3);
        assert_eq!(summary_candidate_limit(3, Some(0)), 0);
        assert_eq!(summary_candidate_limit(3, Some(5)), 5);
        assert_eq!(summary_candidate_limit(3, Some(1)), 1);
    }

    #[tokio::test]
    async fn text_summaries_top_k_zero_disables_summary_lane() {
        // An explicit text_summaries_top_k = 0 sets summary_limit = 0, which
        // both short-circuits the summary vector lane AND skips the
        // `load_summary_text_for_ranked_pairs` backfill (the `summary_limit > 0`
        // gate). Even with a perfectly valid, query-aligned TextSummary indexed,
        // no summaries are reported.
        let db = MockVectorDB::new();
        db.create_collection(DOCUMENT_CHUNK_TYPE, TEXT_FIELD, 2)
            .await
            .unwrap();
        db.create_collection(TEXT_SUMMARY_TYPE, TEXT_FIELD, 2)
            .await
            .unwrap();

        let chunk_id = Uuid::new_v4();
        index_chunk(&db, chunk_id, "rust ownership", None, vec![1.0, 0.0]).await;
        // A valid, aligned summary keyed to the chunk — would be backfilled if
        // the summary lane were enabled.
        let summary_id = Uuid::new_v5(&chunk_id, b"TextSummary");
        index_summary(&db, summary_id, "the summary", chunk_id, vec![1.0, 0.0]).await;

        let vector_db = dyn_vector(db);

        let result = retrieve_hybrid_chunks(
            &vector_db,
            3,
            Some(0),
            None,
            "OR",
            ChunkLaneFusion::default(),
            false,
            &[1.0, 0.0],
            false,
            false,
            None,
            None,
            None,
        )
        .await
        .unwrap();

        // The chunk still comes through the DocumentChunk lane...
        assert_eq!(result.chunks.len(), 1);
        // ...but the summary lane is fully disabled.
        assert!(result.chunk_summaries.is_empty());
    }

    #[tokio::test]
    async fn summary_failing_node_filter_is_not_backfilled() {
        // The winning in-set chunk has a deterministically-paired TextSummary
        // tagged with a DIFFERENT set. The summary lane filters it out, so the
        // ranked pair reaches `load_summary_text_for_ranked_pairs`, which
        // fetches the summary by its deterministic id — and must drop it on the
        // node-filter check (chunks.py: `payload_matches_node_filter`) rather
        // than backfilling its text.
        let db = MockVectorDB::new();
        db.create_collection(DOCUMENT_CHUNK_TYPE, TEXT_FIELD, 2)
            .await
            .unwrap();
        db.create_collection(TEXT_SUMMARY_TYPE, TEXT_FIELD, 2)
            .await
            .unwrap();

        let keep_chunk = Uuid::new_v4();
        index_chunk(
            &db,
            keep_chunk,
            "kept chunk",
            Some(vec!["keep"]),
            vec![1.0, 0.0],
        )
        .await;
        // Deterministic paired summary id, tagged "drop" so it fails ["keep"].
        let summary_id = Uuid::new_v5(&keep_chunk, b"TextSummary");
        index_summary_with_set(
            &db,
            summary_id,
            "the drop-tagged summary",
            keep_chunk,
            vec!["drop"],
            vec![1.0, 0.0],
        )
        .await;

        let vector_db = dyn_vector(db);

        let node_name = vec!["keep".to_string()];
        let result = retrieve_hybrid_chunks(
            &vector_db,
            3,
            None,
            Some(&node_name),
            "OR",
            ChunkLaneFusion::default(),
            false,
            &[1.0, 0.0],
            false,
            false,
            None,
            None,
            None,
        )
        .await
        .unwrap();

        // The in-set chunk survives...
        let keep_str = keep_chunk.to_string();
        assert!(
            result
                .chunks
                .iter()
                .any(|c| c.payload.get("id") == Some(&json!(keep_str))),
            "in-set chunk should survive ranking"
        );
        // ...but its out-of-set summary is never backfilled.
        assert!(
            !result.chunk_summaries.contains_key(&keep_str),
            "summary failing the node filter must not be backfilled"
        );
        assert!(result.chunk_summaries.is_empty());
    }

    #[tokio::test]
    async fn backfilled_source_chunk_failing_node_filter_is_dropped() {
        // A summary-only hit references source chunk C. C is out-of-set
        // (["drop"]) while the request is ["keep"], so the summary reaches the
        // pipeline (its own tag passes) but the retrieve-by-id backfill of C in
        // `load_source_chunks_for_summaries` must drop C on the node filter. A
        // pair whose chunk never lands is skipped in ranking, so C appears in
        // neither the chunks nor the summaries.
        let db = MockVectorDB::new();
        db.create_collection(DOCUMENT_CHUNK_TYPE, TEXT_FIELD, 2)
            .await
            .unwrap();
        db.create_collection(TEXT_SUMMARY_TYPE, TEXT_FIELD, 2)
            .await
            .unwrap();

        // Source chunk C: out-of-set and orthogonal to the query, so it only
        // reaches the pipeline via the summary's source_chunk_id backfill.
        let chunk_c = Uuid::new_v4();
        index_chunk(
            &db,
            chunk_c,
            "drop-tagged source chunk",
            Some(vec!["drop"]),
            vec![0.0, 1.0],
        )
        .await;
        // Summary S references C, is in-set (["keep"]) and query-aligned, so it
        // survives the summary lane's node filter and triggers the backfill.
        let summary_id = Uuid::new_v5(&chunk_c, b"TextSummary");
        index_summary_with_set(
            &db,
            summary_id,
            "the summary",
            chunk_c,
            vec!["keep"],
            vec![1.0, 0.0],
        )
        .await;

        let vector_db = dyn_vector(db);

        let node_name = vec!["keep".to_string()];
        let result = retrieve_hybrid_chunks(
            &vector_db,
            2,
            None,
            Some(&node_name),
            "OR",
            ChunkLaneFusion::default(),
            false,
            &[1.0, 0.0],
            false,
            false,
            None,
            None,
            None,
        )
        .await
        .unwrap();

        let chunk_c_str = chunk_c.to_string();
        assert!(
            !result
                .chunks
                .iter()
                .any(|c| c.payload.get("id") == Some(&json!(chunk_c_str))),
            "backfilled source chunk failing the node filter must not appear in chunks"
        );
        assert!(
            !result.chunk_summaries.contains_key(&chunk_c_str),
            "its summary must not survive either (the pair has no chunk)"
        );
    }
}
