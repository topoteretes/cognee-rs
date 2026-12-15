use std::sync::Arc;

use async_trait::async_trait;
use cognee_embedding::EmbeddingEngine;
use cognee_session::SessionContext;
use cognee_vector::VectorDB;

use crate::retrievers::SearchRetriever;
use crate::retrievers::context_items::{search_results_to_context, with_payload_scores};
use crate::types::{SearchContext, SearchError, SearchOutput, SearchParams, SearchType};

const SUMMARIES_DATA_TYPE: &str = "TextSummary";
const SUMMARIES_FIELD_NAME: &str = "text";
const DEFAULT_TOP_K: usize = 10;

/// SUMMARIES: vector search over the `TextSummary_text` collection.
///
/// # Score direction
///
/// Each item's `score` is the vector layer's **raw distance: lower is a better
/// match** (cosine distance for the built-in stores,
/// `cognee_vector::SearchResult::distance`), and items come closest first —
/// the same direction as Python. As Python's `SummariesRetriever`
/// (`summaries_retriever.py:118-121`), the completion also writes that
/// distance into each item's payload as `payload["score"]`, overwriting any
/// stored `score`; the context items keep the stored payload.
pub struct SummariesRetriever {
    vector_db: Arc<dyn VectorDB>,
    embedding_engine: Arc<dyn EmbeddingEngine>,
    top_k: usize,
}

impl SummariesRetriever {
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
impl SearchRetriever for SummariesRetriever {
    fn search_type(&self) -> SearchType {
        SearchType::Summaries
    }

    fn supports_session_turn_preparation(&self) -> bool {
        false
    }

    fn dataset_scoping(&self) -> super::DatasetScoping {
        super::DatasetScoping::Membership
    }

    async fn get_context(
        &self,
        query: &str,
        params: &SearchParams,
    ) -> Result<SearchContext, SearchError> {
        if !self
            .vector_db
            .has_collection(SUMMARIES_DATA_TYPE, SUMMARIES_FIELD_NAME)
            .await?
        {
            return Err(SearchError::NotFound(
                "missing vector collection: TextSummary_text".to_string(),
            ));
        }

        let embeddings = self.embedding_engine.embed_query(query).await?;
        let query_vector = embeddings.into_iter().next().ok_or_else(|| {
            SearchError::InvalidInput("embedding engine returned no vectors".to_string())
        })?;

        let results = self
            .vector_db
            .search_similar(
                SUMMARIES_DATA_TYPE,
                SUMMARIES_FIELD_NAME,
                &query_vector,
                params.top_k_or(self.top_k),
            )
            .await?;

        search_results_to_context(results)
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
        // `"score"` (`summaries_retriever.py:118-121`).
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

    use crate::retrievers::{SearchRetriever, SummariesRetriever};
    use crate::types::{SearchError, SearchOutput, SearchParams};

    struct TestEmbeddingEngine;

    #[async_trait]
    impl EmbeddingEngine for TestEmbeddingEngine {
        async fn embed(&self, _texts: &[&str]) -> EmbeddingResult<Vec<Vec<f32>>> {
            Ok(vec![vec![0.0, 1.0]])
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
    async fn returns_not_found_when_summaries_collection_missing() {
        let retriever = SummariesRetriever::new(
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
        let retriever = SummariesRetriever::new(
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
        let retriever = SummariesRetriever::new(
            Arc::new(TestVectorDb {
                has_collection: true,
                results: vec![
                    sample_result("first summary", 0.03),
                    sample_result("second summary", 0.12),
                    sample_result("third summary", 0.23),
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
        assert_eq!(context[0].payload["text"], "first summary");
        assert_eq!(context[1].payload["text"], "second summary");
        assert!(context[0].score.unwrap() <= context[1].score.unwrap());
    }

    /// SDK-1123 / Python `summaries_retriever.py:118-121`: the SUMMARIES
    /// answer is each hit's payload with its distance under `"score"` —
    /// overwriting a stored `score` — while the context items keep the
    /// stored payload.
    #[tokio::test]
    async fn completion_payload_carries_the_distance_as_score() {
        let mut stale = sample_result("second summary", 0.75);
        stale.metadata.insert("score".to_string(), json!(42));
        let retriever = SummariesRetriever::new(
            Arc::new(TestVectorDb {
                has_collection: true,
                results: vec![sample_result("first summary", 0.3), stale],
            }),
            Arc::new(TestEmbeddingEngine),
            Some(2),
        );

        let context = retriever
            .get_context("query", &SearchParams::default())
            .await
            .unwrap();
        assert!(context[0].payload.get("score").is_none());
        assert_eq!(context[1].payload["score"], 42);

        let SearchOutput::Items(items) = retriever
            .get_completion(
                "query",
                None,
                &SessionContext::default(),
                &SearchParams::default(),
            )
            .await
            .unwrap()
        else {
            panic!("expected items output");
        };
        assert_eq!(items[0].payload["text"], "first summary");
        assert_eq!(items[0].payload["score"], 0.3);
        assert_eq!(items[1].payload["text"], "second summary");
        assert_eq!(items[1].payload["score"], 0.75);
        for item in &items {
            assert_eq!(
                serde_json::to_string(&item.payload["score"]).unwrap(),
                serde_json::to_string(&item.score).unwrap(),
                "payload score serializes to the same text as the item score"
            );
        }
    }

    /// Pins the documented score direction: a raw distance, lower is a better
    /// match, so the summary aligned with the query ranks first with the
    /// smaller score — the cosine distances 0 and 1, i.e. `1 -` the
    /// similarities 1 and 0 the scores used to carry.
    #[tokio::test]
    async fn score_is_a_distance_lower_is_better() {
        // `TestEmbeddingEngine` embeds every query as `[0, 1]`.
        let db = cognee_vector::BruteForceVectorDB::new();
        db.create_collection("TextSummary", "text", 2)
            .await
            .unwrap();
        let point = |text: &str, vector: Vec<f32>| VectorPoint {
            id: Uuid::new_v4(),
            vector,
            metadata: HashMap::from([("text".to_string(), json!(text))]),
        };
        db.index_points(
            "TextSummary",
            "text",
            &[
                point("off topic", vec![1.0, 0.0]),
                point("on topic", vec![0.0, 1.0]),
            ],
        )
        .await
        .unwrap();

        let retriever =
            SummariesRetriever::new(Arc::new(db), Arc::new(TestEmbeddingEngine), Some(2));
        let context = retriever
            .get_context("query", &SearchParams::default())
            .await
            .unwrap();

        assert_eq!(context[0].payload["text"], "on topic");
        assert!(context[0].score.unwrap() < context[1].score.unwrap());
        assert!(context[0].score.unwrap().abs() < 1e-6);
        assert!((context[1].score.unwrap() - 1.0).abs() < 1e-6);
    }
}
