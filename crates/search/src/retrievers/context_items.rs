use cognee_vector::{SearchResult, VectorDB};

use crate::types::{SearchContext, SearchError, SearchItem};
use crate::utils::evidence::score_to_f64;

pub(crate) fn search_results_to_context(
    results: Vec<SearchResult>,
) -> Result<SearchContext, SearchError> {
    results
        .into_iter()
        .map(|result| {
            let payload = serde_json::to_value(result.metadata)?;
            Ok(SearchItem {
                id: Some(result.id),
                score: Some(result.distance),
                payload,
            })
        })
        .collect()
}

/// Copy each item's `score` into its payload as `payload["score"]`: the
/// shape of Python's CHUNKS and SUMMARIES answer,
/// `public_chunk_payload(hit) | {"score": hit.score}`
/// (`chunks_retriever.py:88-91`, `summaries_retriever.py:118-121`).
///
/// The score is the vector store's raw distance (lower is better). Like
/// Python's dict merge, it always overwrites a `score` key the payload
/// already had. An item without a score, or with a NaN one (JSON has no NaN),
/// writes `null`. A non-object payload is left as is.
///
/// The `f32` goes through its shortest decimal form ([`score_to_f64`]) rather
/// than widening verbatim, so `payload["score"]` serializes to the same text as
/// the item's top-level `score` (`0.1`, not `0.10000000149011612`).
///
/// Only the answer carries the key, as in Python: the context items the
/// retrievers hand to `only_context`, evidence and prompts keep the stored
/// payload unchanged.
pub(crate) fn with_payload_scores(mut items: SearchContext) -> SearchContext {
    for item in &mut items {
        let score = item
            .score
            .and_then(score_to_f64)
            .map_or(serde_json::Value::Null, serde_json::Value::from);
        if let serde_json::Value::Object(payload) = &mut item.payload {
            payload.insert("score".to_string(), score);
        }
    }
    items
}

/// Similarity-search one collection, scoped to a node set when `node_name` is
/// non-empty.
///
/// Python threads `node_name` / `node_name_filter_operator` into
/// `vector_engine.search(...)` for the chunk, RAG and hybrid chunk lanes
/// (`chunks_retriever.py:127-135`, `completion_retriever.py:136-144`,
/// `hybrid/chunks.py:143-175`): the engine filters server-side, then limits,
/// so in-set rows are never crowded out by out-of-set ones. With no node set
/// this is the plain `search_similar` call.
pub(crate) async fn search_node_filtered(
    vector_db: &dyn VectorDB,
    data_type: &str,
    field: &str,
    query_vector: &[f32],
    limit: usize,
    node_name: Option<&[String]>,
    node_name_filter_operator: &str,
) -> Result<SearchContext, SearchError> {
    let results = match node_name {
        Some(names) if !names.is_empty() => {
            vector_db
                .search_similar_filtered(
                    data_type,
                    field,
                    query_vector,
                    limit,
                    Some(names),
                    node_name_filter_operator,
                )
                .await?
        }
        _ => {
            vector_db
                .search_similar(data_type, field, query_vector, limit)
                .await?
        }
    };
    search_results_to_context(results)
}
