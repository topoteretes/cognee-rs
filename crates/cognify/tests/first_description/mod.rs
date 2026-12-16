//! Shared scenario of the first-description test (SDK-1694 F1): two cognify
//! runs, one document each, that describe the same entity differently.
//!
//! On the Postgres graph the entity keeps the description the first run wrote,
//! as Python's Postgres adapter does since SDK-651 (`c3f6e0e77`): the second
//! run's copy of the node differs only in what the adapter does not compare —
//! the description, the write timestamps, the source stamps and the
//! per-document properties Python's node does not carry. The same holds when
//! the second run cognifies into another dataset on the same graph: the
//! dataset id Rust's `belongs_to_set` carries is not content either.

use std::sync::Arc;

use async_trait::async_trait;
use cognee_chunking::{TokenCountMode, TokenCounterKind};
use cognee_cognify::{CognifyConfig, cognify};
use cognee_database::ops::data::create_data;
use cognee_database::ops::datasets::{attach_data_to_dataset, create_dataset};
use cognee_database::{SeaOrmPipelineRunRepository, connect, initialize};
use cognee_embedding::MockEmbeddingEngine;
use cognee_graph::GraphDBTrait;
use cognee_llm::types::{GenerationOptions, GenerationResponse, Message};
use cognee_llm::{Llm, LlmError, LlmResult};
use cognee_models::{Data, Dataset, Entity};
use cognee_ontology::NoOpOntologyResolver;
use cognee_storage::{MockStorage, StorageTrait};
use cognee_vector::MockVectorDB;
use serde_json::{Value, json};
use uuid::Uuid;

const FIRST_TEXT: &str = "TechCorp ranks its search results with DeepSort.";
const SECOND_TEXT: &str = "TechCorp opened an office in Paris.";
const FIRST_DESCRIPTION: &str = "A company that ranks search results.";
const SECOND_DESCRIPTION: &str = "A company with an office in Paris.";

/// Answers extraction with TechCorp, described after the chunk it reads, and
/// summarization with a fixed summary.
struct CannedLlm;

#[async_trait]
impl Llm for CannedLlm {
    async fn generate(
        &self,
        _messages: Vec<Message>,
        _options: Option<GenerationOptions>,
    ) -> LlmResult<GenerationResponse> {
        Err(LlmError::FeatureNotSupported("structured only".to_string()))
    }

    async fn create_structured_output_with_messages_raw(
        &self,
        messages: Vec<Message>,
        json_schema: &Value,
        _options: Option<GenerationOptions>,
    ) -> LlmResult<Value> {
        let properties = json_schema.get("properties");
        if properties.and_then(|p| p.get("summary")).is_some() {
            return Ok(json!({"summary": "TechCorp.", "description": "d"}));
        }
        let prompt = serde_json::to_string(&messages).expect("messages serialize");
        let (description, other) = if prompt.contains("Paris") {
            (SECOND_DESCRIPTION, ("paris", "Paris", "Place"))
        } else {
            (FIRST_DESCRIPTION, ("deepsort", "DeepSort", "Algorithm"))
        };
        Ok(json!({
            "nodes": [
                {"id": "techcorp", "name": "TechCorp", "type": "Organisation",
                 "description": description},
                {"id": other.0, "name": other.1, "type": other.2, "description": "Other."},
            ],
            "edges": [
                {"source_node_id": "techcorp", "target_node_id": other.0,
                 "relationship_name": "relates_to"},
            ],
        }))
    }

    fn model(&self) -> std::borrow::Cow<'_, str> {
        std::borrow::Cow::from("canned")
    }
}

/// Cognify two documents, one run each, into `graph_db`, and return TechCorp's
/// stored description after each run. With `second_dataset` the second run
/// cognifies into another dataset than the first.
async fn descriptions_after_two_runs(
    graph_db: Arc<dyn GraphDBTrait>,
    second_dataset: bool,
) -> (Value, Value) {
    let first_dataset = Uuid::new_v4();
    let datasets = if second_dataset {
        [first_dataset, Uuid::new_v4()]
    } else {
        [first_dataset, first_dataset]
    };
    let owner_id = Uuid::new_v4();
    let conn = connect("sqlite::memory:").await.expect("connect sqlite");
    initialize(&conn).await.expect("initialize");
    for (n, dataset_id) in datasets.into_iter().enumerate() {
        if n > 0 && dataset_id == first_dataset {
            continue;
        }
        create_dataset(
            &conn,
            Dataset::new(format!("first-description-{n}"), owner_id, None, dataset_id),
        )
        .await
        .expect("seed dataset");
    }
    let db = Arc::new(conn);
    let storage: Arc<dyn StorageTrait> = Arc::new(MockStorage::new());
    let techcorp = Entity::id_for("techcorp").to_string();

    let mut descriptions = Vec::new();
    for ((name, text), dataset_id) in [("first.txt", FIRST_TEXT), ("second.txt", SECOND_TEXT)]
        .into_iter()
        .zip(datasets)
    {
        let data_id = Uuid::new_v4();
        let location = storage.store(text.as_bytes(), name).await.expect("store");
        let item = Data::builder(
            data_id,
            name,
            location,
            name,
            "txt",
            "text/plain",
            format!("hash-{data_id}"),
            owner_id,
        )
        .build();
        create_data(&db, item.clone()).await.expect("data row");
        attach_data_to_dataset(&db, dataset_id, data_id)
            .await
            .expect("attach");
        cognify(
            vec![item],
            dataset_id,
            Some(owner_id),
            None,
            None,
            Arc::new(CannedLlm),
            Arc::clone(&storage),
            Arc::clone(&graph_db),
            Arc::new(MockVectorDB::new()),
            Arc::new(MockEmbeddingEngine::new(8)),
            Arc::clone(&db) as Arc<dyn cognee_database::RelationalDb>,
            Arc::new(SeaOrmPipelineRunRepository::new(Arc::clone(&db))),
            Arc::new(cognee_core::RayonThreadPool::with_default_threads().expect("pool")),
            Arc::new(NoOpOntologyResolver::new()),
            &CognifyConfig::default()
                .with_chunk_size(1500)
                .with_token_counter(TokenCounterKind::Word)
                .with_token_count_mode(TokenCountMode::Span),
        )
        .await
        .expect("cognify");
        let node = graph_db
            .get_node(&techcorp)
            .await
            .expect("read TechCorp")
            .expect("TechCorp is in the graph");
        descriptions.push(node.get("description").cloned().unwrap_or(Value::Null));
    }
    let second = descriptions.pop().expect("two runs");
    let first = descriptions.pop().expect("two runs");
    (first, second)
}

/// The second run leaves the first run's description in place.
pub async fn a_second_run_keeps_the_first_description(graph_db: Arc<dyn GraphDBTrait>) {
    let (first, second) = descriptions_after_two_runs(graph_db, false).await;
    assert_eq!(first, json!(FIRST_DESCRIPTION));
    assert_eq!(
        second,
        json!(FIRST_DESCRIPTION),
        "the second run must keep the description the first run wrote"
    );
}

/// A second run into another dataset on the same graph leaves the first
/// run's description in place too: the entity differs only in the dataset id
/// of its `belongs_to_set`, which Python's node does not carry.
pub async fn a_second_dataset_keeps_the_first_description(graph_db: Arc<dyn GraphDBTrait>) {
    let (first, second) = descriptions_after_two_runs(graph_db, true).await;
    assert_eq!(first, json!(FIRST_DESCRIPTION));
    assert_eq!(
        second,
        json!(FIRST_DESCRIPTION),
        "a second dataset's run must keep the description the first run wrote"
    );
}
