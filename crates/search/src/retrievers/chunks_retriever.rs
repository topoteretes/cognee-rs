use std::sync::Arc;

use async_trait::async_trait;
use cognee_embedding::EmbeddingEngine;
use cognee_session::SessionContext;
use cognee_vector::VectorDB;

use crate::retrievers::SearchRetriever;
use crate::retrievers::context_items::{search_node_filtered, with_payload_scores};
use crate::types::{SearchContext, SearchError, SearchOutput, SearchParams, SearchType};

const CHUNKS_DATA_TYPE: &str = "DocumentChunk";
const CHUNKS_FIELD_NAME: &str = "text";
const DEFAULT_TOP_K: usize = 10;

/// CHUNKS: vector search over the `DocumentChunk_text` collection.
///
/// # Score direction
///
/// Each item's `score` is the vector layer's **raw distance: lower is a better
/// match** (cosine distance for the built-in stores,
/// `cognee_vector::SearchResult::distance`), closest first, as Python. As
/// Python's `ChunksRetriever` (`chunks_retriever.py:88-91`), the completion
/// also writes that distance into each item's payload as `payload["score"]`,
/// overwriting any stored `score`; the context items keep the stored payload.
pub struct ChunksRetriever {
    vector_db: Arc<dyn VectorDB>,
    embedding_engine: Arc<dyn EmbeddingEngine>,
    top_k: usize,
}

impl ChunksRetriever {
    pub fn new(
        vector_db: Arc<dyn VectorDB>,
        embedding_engine: Arc<dyn EmbeddingEngine>,
        top_k: Option<usize>,
    ) -> Self {
        Self {
            vector_db,
            embedding_engine,
            top_k: top_k.unwrap_or(DEFAULT_TOP_K),
        }
    }
}

#[async_trait]
impl SearchRetriever for ChunksRetriever {
    fn search_type(&self) -> SearchType {
        SearchType::Chunks
    }

    fn supports_session_turn_preparation(&self) -> bool {
        false
    }

    fn dataset_scoping(&self) -> super::DatasetScoping {
        super::DatasetScoping::Membership
    }

    #[tracing::instrument(
        name = "cognee.retrieval.get_context",
        skip(self, params),
        fields(cognee.retrieval.retriever = "ChunksRetriever")
    )]
    async fn get_context(
        &self,
        query: &str,
        params: &SearchParams,
    ) -> Result<SearchContext, SearchError> {
        if !self
            .vector_db
            .has_collection(CHUNKS_DATA_TYPE, CHUNKS_FIELD_NAME)
            .await?
        {
            return Err(SearchError::NotFound(
                "missing vector collection: DocumentChunk_text".to_string(),
            ));
        }

        let embeddings = self.embedding_engine.embed_query(query).await?;
        let query_vector = embeddings.into_iter().next().ok_or_else(|| {
            SearchError::InvalidInput("embedding engine returned no vectors".to_string())
        })?;

        search_node_filtered(
            self.vector_db.as_ref(),
            CHUNKS_DATA_TYPE,
            CHUNKS_FIELD_NAME,
            &query_vector,
            params.top_k_or(self.top_k),
            params.node_name.as_deref(),
            params.node_name_filter_operator.as_deref().unwrap_or("OR"),
        )
        .await
    }

    async fn get_completion(
        &self,
        query: &str,
        context: Option<SearchContext>,
        _session: &SessionContext,
        params: &SearchParams,
    ) -> Result<SearchOutput, SearchError> {
        let output_context = match context {
            Some(existing_context) => existing_context,
            None => self.get_context(query, params).await?,
        };

        // Python returns each hit's payload with its distance under
        // `"score"` (`chunks_retriever.py:88-91`).
        Ok(SearchOutput::Items(with_payload_scores(output_context)))
    }
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code — panics are acceptable failures"
)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Arc;

    use async_trait::async_trait;
    use cognee_embedding::EmbeddingResult;
    use cognee_embedding::engine::EmbeddingEngine;
    use cognee_vector::{SearchResult, VectorDB, VectorDBResult, VectorPoint};
    use serde_json::json;
    use uuid::Uuid;

    use cognee_session::SessionContext;

    use crate::retrievers::{ChunksRetriever, SearchRetriever};
    use crate::types::{SearchError, SearchOutput, SearchParams};

    struct TestEmbeddingEngine;

    #[async_trait]
    impl EmbeddingEngine for TestEmbeddingEngine {
        async fn embed(&self, _texts: &[&str]) -> EmbeddingResult<Vec<Vec<f32>>> {
            Ok(vec![vec![1.0, 0.0]])
        }

        fn dimension(&self) -> usize {
            2
        }

        fn batch_size(&self) -> usize {
            16
        }

        fn max_sequence_length(&self) -> usize {
            512
        }
    }

    struct TestVectorDb {
        has_collection: bool,
        results: Vec<SearchResult>,
    }

    #[async_trait]
    impl VectorDB for TestVectorDb {
        async fn retrieve(
            &self,
            _data_type: &str,
            _field_name: &str,
            _ids: &[Uuid],
        ) -> VectorDBResult<Vec<SearchResult>> {
            Ok(vec![])
        }

        async fn create_collection(
            &self,
            _data_type: &str,
            _field_name: &str,
            _dimension: usize,
        ) -> VectorDBResult<()> {
            Ok(())
        }

        async fn has_collection(
            &self,
            _data_type: &str,
            _field_name: &str,
        ) -> VectorDBResult<bool> {
            Ok(self.has_collection)
        }

        async fn index_points(
            &self,
            _data_type: &str,
            _field_name: &str,
            _points: &[VectorPoint],
        ) -> VectorDBResult<()> {
            Ok(())
        }

        async fn search_similar(
            &self,
            _data_type: &str,
            _field_name: &str,
            _query_vector: &[f32],
            top_k: usize,
        ) -> VectorDBResult<Vec<SearchResult>> {
            Ok(self.results.iter().take(top_k).cloned().collect())
        }

        async fn delete_collection(
            &self,
            _data_type: &str,
            _field_name: &str,
        ) -> VectorDBResult<()> {
            Ok(())
        }

        async fn delete_points(
            &self,
            _data_type: &str,
            _field_name: &str,
            _point_ids: &[Uuid],
        ) -> VectorDBResult<()> {
            Ok(())
        }

        async fn collection_size(
            &self,
            _data_type: &str,
            _field_name: &str,
        ) -> VectorDBResult<usize> {
            Ok(self.results.len())
        }
    }

    fn sample_result(text: &str, distance: f32) -> SearchResult {
        let mut metadata = HashMap::new();
        metadata.insert("text".to_string(), json!(text));

        SearchResult {
            id: Uuid::new_v4(),
            distance,
            metadata,
        }
    }

    #[tokio::test]
    async fn returns_not_found_when_chunks_collection_missing() {
        let retriever = ChunksRetriever::new(
            Arc::new(TestVectorDb {
                has_collection: false,
                results: vec![],
            }),
            Arc::new(TestEmbeddingEngine),
            Some(2),
        );

        let result = retriever
            .get_context("query", &SearchParams::default())
            .await;

        assert!(matches!(result, Err(SearchError::NotFound(_))));
    }

    #[tokio::test]
    async fn returns_empty_items_when_no_hits() {
        let retriever = ChunksRetriever::new(
            Arc::new(TestVectorDb {
                has_collection: true,
                results: vec![],
            }),
            Arc::new(TestEmbeddingEngine),
            Some(2),
        );

        let output = retriever
            .get_completion(
                "query",
                None,
                &SessionContext::default(),
                &SearchParams::default(),
            )
            .await
            .unwrap();
        match output {
            SearchOutput::Items(items) => assert!(items.is_empty()),
            _ => panic!("expected items output"),
        }
    }

    #[tokio::test]
    async fn respects_top_k_and_ordering() {
        let retriever = ChunksRetriever::new(
            Arc::new(TestVectorDb {
                has_collection: true,
                results: vec![
                    sample_result("first", 0.05),
                    sample_result("second", 0.09),
                    sample_result("third", 0.20),
                ],
            }),
            Arc::new(TestEmbeddingEngine),
            Some(2),
        );

        let context = retriever
            .get_context("query", &SearchParams::default())
            .await
            .unwrap();

        assert_eq!(context.len(), 2);
        assert_eq!(context[0].payload["text"], "first");
        assert_eq!(context[1].payload["text"], "second");
        assert!(context[0].score.unwrap() <= context[1].score.unwrap());
    }

    /// SDK-1123: a CHUNKS item's score is the raw cosine distance, `1 -` the
    /// cosine similarity it used to carry (within 1e-6), nearest first —
    /// including a negative similarity (a distance past 1) and the brute-force
    /// store's zero-norm row, which scores as orthogonal.
    #[tokio::test]
    async fn scores_are_one_minus_the_old_similarity() {
        // `TestEmbeddingEngine` embeds every query as `[1, 0]`.
        let rows: [(&str, [f32; 2]); 5] = [
            ("same", [2.0, 0.0]),
            ("near", [0.8, 0.6]),
            ("orthogonal", [0.0, 3.0]),
            ("zero norm", [0.0, 0.0]),
            ("opposed", [-0.6, -0.8]),
        ];
        let db = cognee_vector::BruteForceVectorDB::new();
        db.create_collection("DocumentChunk", "text", 2)
            .await
            .unwrap();
        let points: Vec<VectorPoint> = rows
            .iter()
            .map(|(text, vector)| {
                VectorPoint::new(Uuid::new_v4(), vector.to_vec()).with_metadata("text", json!(text))
            })
            .collect();
        db.index_points("DocumentChunk", "text", &points)
            .await
            .unwrap();

        let retriever = ChunksRetriever::new(Arc::new(db), Arc::new(TestEmbeddingEngine), Some(5));
        let context = retriever
            .get_context("query", &SearchParams::default())
            .await
            .unwrap();

        // The cosine similarities the items used to carry.
        let old_similarity: HashMap<&str, f32> = HashMap::from([
            ("same", 1.0),
            ("near", 0.8),
            ("orthogonal", 0.0),
            ("zero norm", 0.0),
            ("opposed", -0.6),
        ]);
        let texts: Vec<&str> = context
            .iter()
            .map(|item| item.payload["text"].as_str().unwrap())
            .collect();
        assert_eq!(texts[..2], ["same", "near"]);
        assert_eq!(texts[4], "opposed");
        for item in &context {
            let text = item.payload["text"].as_str().unwrap();
            let score = item.score.unwrap();
            assert!(
                (score - (1.0 - old_similarity[text])).abs() < 1e-6,
                "{text}: {score}"
            );
        }
        assert!(context.windows(2).all(|w| w[0].score <= w[1].score));
    }

    /// SDK-1123 / Python `chunks_retriever.py:88-91`: the CHUNKS answer is
    /// each hit's payload with its distance under `"score"` — overwriting a
    /// `score` the stored payload carried — while the context items keep the
    /// stored payload.
    #[tokio::test]
    async fn completion_payload_carries_the_distance_as_score() {
        let mut stale = sample_result("stale", 0.25);
        stale.metadata.insert("score".to_string(), json!("stored"));
        let retriever = ChunksRetriever::new(
            Arc::new(TestVectorDb {
                has_collection: true,
                results: vec![sample_result("first", 0.1), stale],
            }),
            Arc::new(TestEmbeddingEngine),
            Some(2),
        );

        let context = retriever
            .get_context("query", &SearchParams::default())
            .await
            .unwrap();
        assert!(context[0].payload.get("score").is_none());
        assert_eq!(context[1].payload["score"], "stored");

        let SearchOutput::Items(items) = retriever
            .get_completion(
                "query",
                Some(context),
                &SessionContext::default(),
                &SearchParams::default(),
            )
            .await
            .unwrap()
        else {
            panic!("expected items output");
        };
        assert_eq!(items[0].payload["text"], "first");
        // 0.1 is not dyadic: widening the f32 verbatim would print
        // 0.10000000149011612 here next to the item's own `0.1`.
        assert_eq!(items[0].payload["score"], 0.1);
        assert_eq!(items[1].payload["text"], "stale");
        assert_eq!(items[1].payload["score"], 0.25);
        for item in &items {
            assert_eq!(
                serde_json::to_string(&item.payload["score"]).unwrap(),
                serde_json::to_string(&item.score).unwrap(),
                "payload score serializes to the same text as the item score"
            );
        }
    }

    /// A NaN distance has no JSON number, so its payload score is `null`;
    /// an item without a score writes `null` too, as Python would write
    /// `None`.
    #[tokio::test]
    async fn completion_payload_score_is_null_without_a_finite_score() {
        let retriever = ChunksRetriever::new(
            Arc::new(TestVectorDb {
                has_collection: true,
                results: vec![],
            }),
            Arc::new(TestEmbeddingEngine),
            Some(2),
        );
        let context = vec![
            crate::types::SearchItem {
                id: None,
                score: Some(f32::NAN),
                payload: json!({"text": "nan"}),
            },
            crate::types::SearchItem {
                id: None,
                score: None,
                payload: json!({"text": "none", "score": 0.1}),
            },
        ];
        let SearchOutput::Items(items) = retriever
            .get_completion(
                "query",
                Some(context),
                &SessionContext::default(),
                &SearchParams::default(),
            )
            .await
            .unwrap()
        else {
            panic!("expected items output");
        };
        assert!(items[0].payload["score"].is_null());
        assert!(items[1].payload["score"].is_null());
    }

    /// Three chunks: `x` only, `x`+`y`, `y` only — all equidistant from the
    /// query, so only the node filter decides what comes back.
    async fn node_set_fixture() -> Arc<dyn VectorDB> {
        let db = cognee_vector::BruteForceVectorDB::new();
        db.create_collection("DocumentChunk", "text", 2)
            .await
            .unwrap();
        let point = |text: &str, sets: &[&str]| VectorPoint {
            id: Uuid::new_v4(),
            vector: vec![1.0, 0.0],
            metadata: HashMap::from([
                ("text".to_string(), json!(text)),
                ("belongs_to_set".to_string(), json!(sets)),
            ]),
        };
        db.index_points(
            "DocumentChunk",
            "text",
            &[
                point("x only", &["x"]),
                point("x and y", &["x", "y"]),
                point("y only", &["y"]),
            ],
        )
        .await
        .unwrap();
        Arc::new(db)
    }

    async fn texts_for(node_name: Option<&[&str]>, operator: Option<&str>) -> Vec<String> {
        let retriever = ChunksRetriever::new(
            node_set_fixture().await,
            Arc::new(TestEmbeddingEngine),
            Some(10),
        );
        let params = SearchParams {
            node_name: node_name.map(|names| names.iter().map(|n| n.to_string()).collect()),
            node_name_filter_operator: operator.map(str::to_string),
            ..SearchParams::default()
        };
        let mut texts: Vec<String> = retriever
            .get_context("query", &params)
            .await
            .unwrap()
            .into_iter()
            .map(|item| item.payload["text"].as_str().unwrap().to_string())
            .collect();
        texts.sort();
        texts
    }

    /// Python passes `node_name` / `node_name_filter_operator` to the vector
    /// search (`chunks_retriever.py:127-135`); CHUNKS used to ignore both.
    #[tokio::test]
    async fn node_name_scopes_the_chunk_search() {
        assert_eq!(texts_for(None, None).await, ["x and y", "x only", "y only"]);
        // OR is the default operator.
        assert_eq!(texts_for(Some(&["x"]), None).await, ["x and y", "x only"]);
        assert_eq!(
            texts_for(Some(&["x", "y"]), Some("OR")).await,
            ["x and y", "x only", "y only"]
        );
        assert_eq!(texts_for(Some(&["x", "y"]), Some("AND")).await, ["x and y"]);
    }
}
