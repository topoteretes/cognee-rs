use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use cognee_graph::{GraphDBTrait, GraphDBTraitExt, node_label_contains};
use cognee_llm::{GenerationOptions, Llm, LlmExt, Message};
use cognee_session::SessionContext;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::retrievers::{SearchRetriever, SearchRetrieverRef};
use crate::types::{
    Rule, SearchContext, SearchError, SearchItem, SearchOutput, SearchParams, SearchType,
};

const DEFAULT_FEELING_LUCKY_PROMPT: &str = "\
You are an expert query analyzer for a **GraphRAG system**. Your primary goal is to analyze a user's query and select the single most appropriate `SearchType` tool to answer it.

Here are the available `SearchType` tools and their specific functions:

- **`SUMMARIES`**: The `SUMMARIES` search type retrieves summarized information from the knowledge graph.

  **Best for:**

  - Getting concise overviews of topics
  - Summarizing large amounts of information
  - Quick understanding of complex subjects

  **Best for:**

  - Discovering how entities are connected
  - Understanding relationships between concepts
  - Exploring the structure of your knowledge graph

* **`CHUNKS`**: The `CHUNKS` search type retrieves specific facts and information chunks from the knowledge graph.

  **Best for:**

  - Finding specific facts
  - Getting direct answers to questions
  - Retrieving precise information

* **`RAG_COMPLETION`**: Use for direct factual questions that can likely be answered by retrieving a specific text passage from a document. It does not use the graph's relationship structure.

  **Best for:**

  - Getting detailed explanations or comprehensive answers
  - Combining multiple pieces of information
  - Getting a single, coherent answer that is generated from relevant text passages

* **`GRAPH_COMPLETION`**: The `GRAPH_COMPLETION` search type leverages the graph structure to provide more contextually aware completions.

  **Best for:**

  - Complex queries requiring graph traversal
  - Questions that benefit from understanding relationships
  - Queries where context from connected entities matters

* **`GRAPH_SUMMARY_COMPLETION`**: The `GRAPH_SUMMARY_COMPLETION` search type combines graph traversal with summarization to provide concise but comprehensive answers.

  **Best for:**

  - Getting summarized information that requires understanding relationships
  - Complex topics that need concise explanations
  - Queries that benefit from both graph structure and summarization

* **`GRAPH_COMPLETION_COT`**: The `GRAPH_COMPLETION_COT` search type combines graph traversal with chain of thought to provide answers to complex multi hop questions.

  **Best for:**

  - Multi-hop questions that require following several linked concepts or entities
  - Tracing relational paths in a knowledge graph while also getting clear step-by-step reasoning
  - Summarizing completx linkages into a concise, human-readable answer once all hops have been explored

* **`GRAPH_COMPLETION_CONTEXT_EXTENSION`**: The `GRAPH_COMPLETION_CONTEXT_EXTENSION` search type combines graph traversal with multi-round context extension.

  **Best for:**

  - Iterative, multi-hop queries where intermediate facts aren't all present upfront
  - Complex linkages that benefit from multi-round \"search → extend context → reason\" loops to uncover deep connections.
  - Sparse or evolving graphs that require on-the-fly expansion—issuing follow-up searches to discover missing nodes or properties

* **`CODE`**: The `CODE` search type is specialized for retrieving and understanding code-related information from the knowledge graph.

  **Best for:**

  - Code-related queries
  - Programming examples and patterns
  - Technical documentation searches

* **`CYPHER`**: The `CYPHER` search type allows user to execute raw Cypher queries directly against your graph database.

  **Best for:**

  - Executing precise graph queries with full control
  - Leveraging Cypher features and functions
  - Getting raw data directly from the graph database

* **`NATURAL_LANGUAGE`**: The `NATURAL_LANGUAGE` search type translates a natural language question into a precise Cypher query that is executed directly against the graph database.

  **Best for:**

  - Getting precise, structured answers from the graph using natural language.
  - Performing advanced graph operations like filtering and aggregating data using natural language.
  - Asking precise, database-style questions without needing to write Cypher.

**Examples:**

Query: \"Summarize the key findings from these research papers\"
Response: `SUMMARIES`

Query: \"When was Einstein born?\"
Response: `CHUNKS`

Query: \"Explain Einstein's contributions to physics\"
Response: `RAG_COMPLETION`

Query: \"Provide a comprehensive analysis of how these papers contribute to the field\"
Response: `GRAPH_COMPLETION`

Query: \"Explain the overall architecture of this codebase\"
Response: `GRAPH_SUMMARY_COMPLETION`

Query: \"Who was the father of the person who invented the lightbulb\"
Response: `GRAPH_COMPLETION_COT`

Query: \"What county was XY born in\"
Response: `GRAPH_COMPLETION_CONTEXT_EXTENSION`

Query: \"How to implement authentication in this codebase\"
Response: `CODE`

Query: \"MATCH (n) RETURN labels(n) as types, n.name as name LIMIT 10\"
Response: `CYPHER`

Query: \"Get all nodes connected to John\"
Response: `NATURAL_LANGUAGE`



Your response MUST be a single word, consisting of only the chosen `SearchType` name. Do not provide any explanation.";
const DEFAULT_FEELING_LUCKY_FALLBACK: SearchType = SearchType::RagCompletion;

const DEFAULT_FEEDBACK_PROMPT: &str = "Extract user feedback sentiment and a numeric score in range [-1, 1]. Return JSON with fields: sentiment (string), score (number).";
const DEFAULT_FEEDBACK_EDGE_REL: &str = "HAS_FEEDBACK";
const DEFAULT_FEEDBACK_LAST_K: usize = 5;

const DEFAULT_RULE_NODE_SET: &str = "coding_agent_rules";

/// Substrings a node's type-ish label must contain to be an interaction / a
/// coding rule. The same constant is both pushed into the store's own query and
/// re-applied to the rows that come back, so the two cannot disagree.
const INTERACTION_LABEL_NEEDLE: &str = "interaction";
const RULE_LABEL_NEEDLE: &str = "rule";

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
struct FeedbackAnalysis {
    sentiment: String,
    score: f32,
}

#[derive(Debug, Serialize)]
struct FeedbackNode {
    id: String,
    #[serde(rename = "type")]
    kind: String,
    text: String,
    sentiment: String,
    score: f32,
    created_at: String,
}

pub struct FeelingLuckyRetriever {
    llm: Arc<dyn Llm>,
    retrievers: HashMap<SearchType, SearchRetrieverRef>,
    fallback_search_type: SearchType,
    generation_options: Option<GenerationOptions>,
    /// The last query's pick. One search calls this retriever more than once
    /// (`get_context`, then `get_completion` or `completion_messages`); the
    /// selector is an LLM call, so asking again could pick a different
    /// retriever for the second half of the same search — context from one,
    /// prompt from another — and pays for a second call.
    last_selection: std::sync::Mutex<Option<(String, SearchType)>>,
}

impl FeelingLuckyRetriever {
    pub fn new(
        llm: Arc<dyn Llm>,
        retrievers: HashMap<SearchType, SearchRetrieverRef>,
        fallback_search_type: Option<SearchType>,
        generation_options: Option<GenerationOptions>,
    ) -> Self {
        Self {
            llm,
            retrievers,
            fallback_search_type: fallback_search_type.unwrap_or(DEFAULT_FEELING_LUCKY_FALLBACK),
            generation_options,
            last_selection: std::sync::Mutex::new(None),
        }
    }

    fn parse_search_type(raw: &str) -> Option<SearchType> {
        let normalized = raw
            .trim()
            .trim_matches('"')
            .replace([' ', '-'], "_")
            .to_ascii_uppercase();

        serde_json::from_value::<SearchType>(Value::String(normalized)).ok()
    }

    #[allow(clippy::unwrap_used, reason = "lock poison is unrecoverable")]
    async fn select_retriever(&self, query: &str) -> Result<SearchRetrieverRef, SearchError> {
        let remembered = self
            .last_selection
            .lock()
            .unwrap()
            .as_ref()
            .filter(|(last_query, _)| last_query == query)
            .map(|(_, search_type)| *search_type);
        let search_type = match remembered {
            Some(search_type) => search_type,
            None => {
                let search_type = self.choose_search_type(query).await;
                *self.last_selection.lock().unwrap() = Some((query.to_string(), search_type));
                search_type
            }
        };
        self.retrievers
            .get(&search_type)
            .cloned()
            .ok_or(SearchError::UnsupportedSearchType(search_type))
    }

    /// Ask the LLM which search type fits `query`; the fallback type when the
    /// answer is unusable or names a type that is not registered.
    async fn choose_search_type(&self, query: &str) -> SearchType {
        let selector_prompt = DEFAULT_FEELING_LUCKY_PROMPT.to_string();

        let response = self
            .llm
            .generate(
                vec![
                    Message::system(selector_prompt),
                    Message::user(query.to_string()),
                ],
                self.generation_options.clone(),
            )
            .await;

        // CODE runs one exact graph operation driven by a structured
        // `code_query`, which no free-form query carries: an answer naming it
        // falls back, as Python's `select_search_type` excludes it.
        let selected_type = response
            .ok()
            .and_then(|completion| Self::parse_search_type(completion.content.as_str()))
            .filter(|search_type| {
                !matches!(search_type, SearchType::FeelingLucky | SearchType::Code)
            });

        selected_type
            .filter(|search_type| self.retrievers.contains_key(search_type))
            .unwrap_or(self.fallback_search_type)
    }
}

#[async_trait]
impl SearchRetriever for FeelingLuckyRetriever {
    fn search_type(&self) -> SearchType {
        SearchType::FeelingLucky
    }

    // Python resolves FEELING_LUCKY to the selected retriever before the turn
    // is prepared; the orchestrator does the same through this hook.
    async fn resolve_for_query(
        &self,
        query: &str,
    ) -> Result<Option<SearchRetrieverRef>, SearchError> {
        self.select_retriever(query).await.map(Some)
    }

    async fn get_context(
        &self,
        query: &str,
        params: &SearchParams,
    ) -> Result<SearchContext, SearchError> {
        self.select_retriever(query)
            .await?
            .get_context(query, params)
            .await
    }

    async fn get_completion(
        &self,
        query: &str,
        context: Option<SearchContext>,
        session: &SessionContext,
        params: &SearchParams,
    ) -> Result<SearchOutput, SearchError> {
        self.select_retriever(query)
            .await?
            .get_completion(query, context, session, params)
            .await
    }

    async fn completion_messages(
        &self,
        query: &str,
        context: &SearchContext,
        session: &SessionContext,
        params: &SearchParams,
    ) -> Result<Option<Vec<Message>>, SearchError> {
        self.select_retriever(query)
            .await?
            .completion_messages(query, context, session, params)
            .await
    }

    async fn only_context_output(
        &self,
        query: &str,
        context: &SearchContext,
        params: &SearchParams,
    ) -> Result<Option<SearchOutput>, SearchError> {
        self.select_retriever(query)
            .await?
            .only_context_output(query, context, params)
            .await
    }
}

pub struct FeedbackRetriever {
    graph_db: Arc<dyn GraphDBTrait>,
    llm: Arc<dyn Llm>,
    last_k: usize,
    generation_options: Option<GenerationOptions>,
}

impl FeedbackRetriever {
    pub fn new(
        graph_db: Arc<dyn GraphDBTrait>,
        llm: Arc<dyn Llm>,
        last_k: Option<usize>,
        generation_options: Option<GenerationOptions>,
    ) -> Self {
        Self {
            graph_db,
            llm,
            last_k: last_k.unwrap_or(DEFAULT_FEEDBACK_LAST_K),
            generation_options,
        }
    }

    async fn extract_feedback(&self, feedback_text: &str) -> Result<FeedbackAnalysis, SearchError> {
        let analysis: FeedbackAnalysis = self
            .llm
            .create_structured_output_with_messages(
                vec![
                    Message::system(DEFAULT_FEEDBACK_PROMPT.to_string()),
                    Message::user(feedback_text.to_string()),
                ],
                self.generation_options.clone(),
            )
            .await
            .map_err(SearchError::from)?;
        Ok(analysis)
    }

    fn is_interaction_node(node_data: &HashMap<Cow<'static, str>, Value>) -> bool {
        node_label_contains(node_data, INTERACTION_LABEL_NEEDLE)
    }

    fn parse_node_timestamp(
        node_data: &HashMap<Cow<'static, str>, Value>,
    ) -> Option<DateTime<Utc>> {
        ["updated_at", "created_at", "timestamp"]
            .iter()
            .filter_map(|key| node_data.get(*key).and_then(Value::as_str))
            .find_map(|text| DateTime::parse_from_rfc3339(text).ok())
            .map(|time| time.with_timezone(&Utc))
    }

    async fn recent_interaction_ids(&self) -> Result<Vec<String>, SearchError> {
        // Ask the store for interaction-labelled node rows instead of the whole
        // graph. The result is only a candidate set (see
        // `get_candidate_nodes_by_label`), so `is_interaction_node` still has
        // the last word. On the adapters that override that method the edge
        // half — which this function never looked at — is not read at all; on
        // the trait default it still is, and this is then no worse than the
        // `get_graph_data()` call it replaced.
        let nodes = self
            .graph_db
            .get_candidate_nodes_by_label(INTERACTION_LABEL_NEEDLE)
            .await?;

        let mut interactions = nodes
            .into_iter()
            .filter(|(_, node_data)| Self::is_interaction_node(node_data))
            .map(|(node_id, node_data)| (node_id, Self::parse_node_timestamp(&node_data)))
            .collect::<Vec<_>>();

        interactions.sort_by_key(|i| std::cmp::Reverse(i.1));

        Ok(interactions
            .into_iter()
            .take(self.last_k)
            .map(|(node_id, _)| node_id)
            .collect())
    }

    async fn store_feedback(
        &self,
        feedback_text: &str,
        analysis: &FeedbackAnalysis,
    ) -> Result<Uuid, SearchError> {
        let feedback_id = Uuid::new_v4();

        let node = FeedbackNode {
            id: feedback_id.to_string(),
            kind: "Feedback".to_string(),
            text: feedback_text.to_string(),
            sentiment: analysis.sentiment.clone(),
            score: analysis.score,
            created_at: Utc::now().to_rfc3339(),
        };

        self.graph_db.add_node(&node).await?;

        let interaction_ids = self.recent_interaction_ids().await?;
        let edge_props = HashMap::from([
            (Cow::Borrowed("score"), json!(analysis.score)),
            (Cow::Borrowed("sentiment"), json!(analysis.sentiment)),
        ]);

        for interaction_id in interaction_ids {
            self.graph_db
                .add_edge(
                    &feedback_id.to_string(),
                    &interaction_id,
                    DEFAULT_FEEDBACK_EDGE_REL,
                    Some(edge_props.clone()),
                )
                .await?;
        }

        Ok(feedback_id)
    }
}

#[async_trait]
impl SearchRetriever for FeedbackRetriever {
    fn search_type(&self) -> SearchType {
        SearchType::Feedback
    }

    // Not a Python `BaseRetriever`: the message is the feedback, not a turn.
    fn supports_session_turn_preparation(&self) -> bool {
        false
    }

    fn dataset_scoping(&self) -> super::DatasetScoping {
        super::DatasetScoping::NotDatasetData
    }

    async fn get_context(
        &self,
        query: &str,
        _params: &SearchParams,
    ) -> Result<SearchContext, SearchError> {
        let analysis = self.extract_feedback(query).await?;

        Ok(vec![SearchItem {
            id: None,
            score: Some(analysis.score),
            payload: json!({
                "feedback_text": query,
                "sentiment": analysis.sentiment,
                "score": analysis.score,
            }),
        }])
    }

    async fn get_completion(
        &self,
        query: &str,
        _context: Option<SearchContext>,
        _session: &SessionContext,
        _params: &SearchParams,
    ) -> Result<SearchOutput, SearchError> {
        let analysis = self.extract_feedback(query).await?;
        let feedback_id = self.store_feedback(query, &analysis).await?;

        Ok(SearchOutput::Ack {
            message: format!(
                "Feedback stored (id: {feedback_id}, sentiment: {}, score: {:.3})",
                analysis.sentiment, analysis.score
            ),
        })
    }
}

pub struct CodingRulesRetriever {
    graph_db: Arc<dyn GraphDBTrait>,
    default_rule_sets: Vec<String>,
}

impl CodingRulesRetriever {
    pub fn new(graph_db: Arc<dyn GraphDBTrait>, default_rule_sets: Option<Vec<String>>) -> Self {
        Self {
            graph_db,
            default_rule_sets: default_rule_sets
                .unwrap_or_else(|| vec![DEFAULT_RULE_NODE_SET.to_string()]),
        }
    }

    fn parse_rule_sets(&self, query: &str) -> HashSet<String> {
        if query.trim().is_empty() {
            return self.default_rule_sets.iter().cloned().collect();
        }

        query
            .split([',', ';', '\n'])
            .map(str::trim)
            .filter(|entry| !entry.is_empty())
            .map(ToString::to_string)
            .collect()
    }

    fn is_rule_node(node_data: &HashMap<Cow<'static, str>, Value>) -> bool {
        node_label_contains(node_data, RULE_LABEL_NEEDLE)
    }

    async fn load_rules(&self, query: &str) -> Result<Vec<Rule>, SearchError> {
        if self.graph_db.is_empty().await? {
            return Ok(vec![]);
        }

        let requested_sets = self.parse_rule_sets(query);
        // Same narrowing as `FeedbackRetriever::recent_interaction_ids`: rule
        // rows only on the overriding adapters, and `is_rule_node` re-checked
        // below because the store is allowed to hand back a superset.
        let nodes = self
            .graph_db
            .get_candidate_nodes_by_label(RULE_LABEL_NEEDLE)
            .await?;

        let mut rules = nodes
            .into_iter()
            .filter_map(|(_node_id, node_data)| {
                if !Self::is_rule_node(&node_data) {
                    return None;
                }

                let node_set = node_data
                    .get("node_set")
                    .and_then(Value::as_str)
                    .unwrap_or(DEFAULT_RULE_NODE_SET)
                    .to_string();

                if !requested_sets.contains(&node_set) {
                    return None;
                }

                let text = node_data
                    .get("text")
                    .and_then(Value::as_str)
                    .or_else(|| node_data.get("rule").and_then(Value::as_str))
                    .unwrap_or("")
                    .trim()
                    .to_string();

                if text.is_empty() {
                    return None;
                }

                Some(Rule { node_set, text })
            })
            .collect::<Vec<_>>();

        rules.sort_by(|left, right| {
            left.node_set
                .cmp(&right.node_set)
                .then_with(|| left.text.cmp(&right.text))
        });

        Ok(rules)
    }
}

#[async_trait]
impl SearchRetriever for CodingRulesRetriever {
    fn search_type(&self) -> SearchType {
        SearchType::CodingRules
    }

    async fn get_context(
        &self,
        query: &str,
        _params: &SearchParams,
    ) -> Result<SearchContext, SearchError> {
        Ok(self
            .load_rules(query)
            .await?
            .into_iter()
            .map(|rule| SearchItem {
                id: None,
                score: None,
                payload: json!({
                    "node_set": rule.node_set,
                    "text": rule.text,
                }),
            })
            .collect())
    }

    async fn get_completion(
        &self,
        query: &str,
        context: Option<SearchContext>,
        _session: &SessionContext,
        _params: &SearchParams,
    ) -> Result<SearchOutput, SearchError> {
        let rules = match context {
            Some(items) => items
                .into_iter()
                .filter_map(|item| {
                    Some(Rule {
                        node_set: item.payload.get("node_set")?.as_str()?.to_string(),
                        text: item.payload.get("text")?.as_str()?.to_string(),
                    })
                })
                .collect::<Vec<_>>(),
            None => self.load_rules(query).await?,
        };

        Ok(SearchOutput::Rules(rules))
    }
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code — panics are acceptable failures"
)]
mod tests {
    use std::collections::{HashMap, VecDeque};
    use std::sync::{Arc, Mutex};

    use async_trait::async_trait;
    use chrono::Utc;
    use cognee_graph::{GraphDBTrait, GraphDBTraitExt, MockGraphDB};
    use cognee_llm::{
        GenerationOptions, GenerationResponse, Llm, LlmError, LlmResult, Message, TokenUsage,
    };

    use serde::Serialize;

    use cognee_session::SessionContext;

    use super::{CodingRulesRetriever, FeedbackAnalysis, FeedbackRetriever, FeelingLuckyRetriever};
    use crate::retrievers::{SearchRetriever, SearchRetrieverRef};
    use crate::types::{SearchContext, SearchError, SearchOutput, SearchParams, SearchType};
    use uuid::Uuid;

    #[derive(Default)]
    struct TestLlm {
        plain_responses: Mutex<VecDeque<String>>,
        feedback_response: Option<FeedbackAnalysis>,
    }

    #[async_trait]
    impl Llm for TestLlm {
        async fn generate(
            &self,
            _messages: Vec<Message>,
            _options: Option<GenerationOptions>,
        ) -> LlmResult<GenerationResponse> {
            Ok(GenerationResponse {
                content: self
                    .plain_responses
                    .lock()
                    .unwrap()
                    .pop_front()
                    .unwrap_or_else(|| "RAG_COMPLETION".to_string()),
                model: "test-model".to_string(),
                usage: Some(TokenUsage {
                    prompt_tokens: 1,
                    completion_tokens: 1,
                    total_tokens: 2,
                }),
                finish_reason: Some("stop".to_string()),
            })
        }

        async fn create_structured_output_with_messages_raw(
            &self,
            _messages: Vec<Message>,
            _json_schema: &serde_json::Value,
            _options: Option<GenerationOptions>,
        ) -> LlmResult<serde_json::Value> {
            let response = self
                .feedback_response
                .clone()
                .ok_or_else(|| LlmError::ConfigError("missing feedback response".to_string()))?;

            serde_json::to_value(response).map_err(|error| LlmError::ConfigError(error.to_string()))
        }

        fn model(&self) -> std::borrow::Cow<'_, str> {
            std::borrow::Cow::from("test-model")
        }
    }

    struct FixedRetriever {
        kind: SearchType,
        text: String,
    }

    #[async_trait]
    impl SearchRetriever for FixedRetriever {
        fn search_type(&self) -> SearchType {
            self.kind
        }

        async fn get_context(
            &self,
            _query: &str,
            _params: &SearchParams,
        ) -> Result<SearchContext, SearchError> {
            Ok(vec![])
        }

        async fn get_completion(
            &self,
            _query: &str,
            _context: Option<SearchContext>,
            _session: &SessionContext,
            _params: &SearchParams,
        ) -> Result<SearchOutput, SearchError> {
            Ok(SearchOutput::Text(self.text.clone()))
        }

        async fn completion_messages(
            &self,
            _query: &str,
            _context: &SearchContext,
            _session: &SessionContext,
            _params: &SearchParams,
        ) -> Result<Option<Vec<Message>>, SearchError> {
            Ok(Some(vec![
                Message::system("system"),
                Message::user(self.text.clone()),
            ]))
        }
    }

    #[derive(Serialize)]
    struct TestNode {
        id: String,
        #[serde(rename = "type")]
        kind: String,
        node_set: Option<String>,
        text: Option<String>,
        created_at: Option<String>,
    }

    /// A node whose label lives under a key other than `type`, to prove the
    /// narrowed read still finds it. `MockGraphDB` stores whatever the writer
    /// serialised, so `kind`/`labels` land in the flat node map exactly as they
    /// would after `PgGraphAdapter` merges the `properties` jsonb back in.
    #[derive(Serialize)]
    struct LabelledNode {
        id: String,
        kind: Option<String>,
        labels: Option<Vec<String>>,
        node_set: Option<String>,
        text: Option<String>,
        created_at: Option<String>,
    }

    /// Fill the graph with rows neither retriever wants, so a full scan is
    /// visibly more expensive than a narrowed read.
    async fn add_noise(graph_db: &MockGraphDB) {
        for i in 0..20 {
            graph_db
                .add_node(&TestNode {
                    id: format!("chunk-{i}"),
                    kind: "DocumentChunk".to_string(),
                    node_set: None,
                    text: Some(format!("body {i}")),
                    created_at: None,
                })
                .await
                .unwrap();
        }
        for i in 0..19 {
            graph_db
                .add_edge(
                    &format!("chunk-{i}"),
                    &format!("chunk-{}", i + 1),
                    "NEXT",
                    None,
                )
                .await
                .unwrap();
        }
    }

    #[tokio::test]
    async fn coding_rules_retriever_does_not_scan_the_whole_graph() {
        let graph_db = Arc::new(MockGraphDB::new());
        add_noise(&graph_db).await;
        graph_db
            .add_node(&TestNode {
                id: Uuid::new_v4().to_string(),
                kind: "Rule".to_string(),
                node_set: Some("coding_agent_rules".to_string()),
                text: Some("Prefer explicit error handling".to_string()),
                created_at: None,
            })
            .await
            .unwrap();

        let retriever = CodingRulesRetriever::new(graph_db.clone(), None);
        let output = retriever
            .get_completion(
                "coding_agent_rules",
                None,
                &SessionContext::default(),
                &SearchParams::default(),
            )
            .await
            .unwrap();

        match output {
            SearchOutput::Rules(rules) => assert_eq!(rules.len(), 1),
            _ => panic!("expected rules output"),
        }

        let log = graph_db.get_call_log();
        assert!(
            log.contains(&"get_candidate_nodes_by_label".to_string()),
            "rule loading must go through the narrowed read, got {log:?}"
        );
        assert!(
            !log.contains(&"get_graph_data".to_string())
                && !log.contains(&"get_filtered_graph_data".to_string()),
            "rule loading must not materialise the whole graph, got {log:?}"
        );
    }

    #[tokio::test]
    async fn feedback_retriever_does_not_scan_the_whole_graph() {
        let graph_db = Arc::new(MockGraphDB::new());
        add_noise(&graph_db).await;
        graph_db
            .add_node(&TestNode {
                id: Uuid::new_v4().to_string(),
                kind: "Interaction".to_string(),
                node_set: None,
                text: Some("Q/A interaction".to_string()),
                created_at: Some(Utc::now().to_rfc3339()),
            })
            .await
            .unwrap();

        let llm = Arc::new(TestLlm {
            plain_responses: Mutex::new(VecDeque::new()),
            feedback_response: Some(FeedbackAnalysis {
                sentiment: "positive".to_string(),
                score: 0.5,
            }),
        });

        let retriever = FeedbackRetriever::new(graph_db.clone(), llm, Some(3), None);
        retriever
            .get_completion(
                "Great answer",
                None,
                &SessionContext::default(),
                &SearchParams::default(),
            )
            .await
            .unwrap();

        // Snapshot before asserting on the graph itself — `get_graph_data` is
        // logged, so reading it first would poison the assertion below.
        let log = graph_db.get_call_log();
        assert!(
            log.contains(&"get_candidate_nodes_by_label".to_string()),
            "interaction lookup must go through the narrowed read, got {log:?}"
        );
        assert!(
            !log.contains(&"get_graph_data".to_string())
                && !log.contains(&"get_filtered_graph_data".to_string()),
            "interaction lookup must not materialise the whole graph, got {log:?}"
        );

        let (_nodes, edges) = graph_db.get_graph_data().await.unwrap();
        assert!(
            edges
                .iter()
                .any(|(_, _, relationship, _)| relationship == "HAS_FEEDBACK"),
            "the feedback edge to the interaction node must still be written"
        );
    }

    /// Equivalence pin (passes before and after the narrowing): the label may
    /// sit under `kind` or `labels` rather than the `type` column, so the
    /// narrowed read must not degenerate into an exact match on `type` — which
    /// is all `get_filtered_graph_data` can express.
    #[tokio::test]
    async fn narrowed_read_still_finds_labels_outside_the_type_column() {
        let graph_db = Arc::new(MockGraphDB::new());
        add_noise(&graph_db).await;
        graph_db
            .add_node(&LabelledNode {
                id: "rule-in-labels".to_string(),
                kind: None,
                labels: Some(vec!["Node".to_string(), "CodingRule".to_string()]),
                node_set: Some("coding_agent_rules".to_string()),
                text: Some("Labels-only rule".to_string()),
                created_at: None,
            })
            .await
            .unwrap();
        graph_db
            .add_node(&LabelledNode {
                id: "interaction-in-kind".to_string(),
                kind: Some("UserInteraction".to_string()),
                labels: None,
                node_set: None,
                text: Some("kind-only interaction".to_string()),
                created_at: Some(Utc::now().to_rfc3339()),
            })
            .await
            .unwrap();

        let rules = CodingRulesRetriever::new(graph_db.clone(), None)
            .get_completion(
                "coding_agent_rules",
                None,
                &SessionContext::default(),
                &SearchParams::default(),
            )
            .await
            .unwrap();
        match rules {
            SearchOutput::Rules(rules) => {
                assert_eq!(rules.len(), 1);
                assert_eq!(rules[0].text, "Labels-only rule");
            }
            _ => panic!("expected rules output"),
        }

        let llm = Arc::new(TestLlm {
            plain_responses: Mutex::new(VecDeque::new()),
            feedback_response: Some(FeedbackAnalysis {
                sentiment: "positive".to_string(),
                score: 1.0,
            }),
        });
        FeedbackRetriever::new(graph_db.clone(), llm, Some(3), None)
            .get_completion(
                "Nice",
                None,
                &SessionContext::default(),
                &SearchParams::default(),
            )
            .await
            .unwrap();

        let (_nodes, edges) = graph_db.get_graph_data().await.unwrap();
        assert!(
            edges.iter().any(|(_, target, relationship, _)| {
                relationship == "HAS_FEEDBACK" && target == "interaction-in-kind"
            }),
            "the kind-only interaction node must still be linked to the feedback"
        );
    }

    #[tokio::test]
    async fn feeling_lucky_falls_back_on_invalid_selection() {
        let llm = Arc::new(TestLlm {
            plain_responses: Mutex::new(VecDeque::from(["NOT_A_REAL_TYPE".to_string()])),
            feedback_response: None,
        });

        let rag: SearchRetrieverRef = Arc::new(FixedRetriever {
            kind: SearchType::RagCompletion,
            text: "fallback rag".to_string(),
        });
        let chunks: SearchRetrieverRef = Arc::new(FixedRetriever {
            kind: SearchType::Chunks,
            text: "chunks result".to_string(),
        });

        let retriever = FeelingLuckyRetriever::new(
            llm,
            HashMap::from([
                (SearchType::RagCompletion, Arc::clone(&rag)),
                (SearchType::Chunks, chunks),
            ]),
            Some(SearchType::RagCompletion),
            None,
        );

        let output = retriever
            .get_completion(
                "hello",
                None,
                &SessionContext::default(),
                &SearchParams::default(),
            )
            .await
            .unwrap();
        match output {
            SearchOutput::Text(text) => assert_eq!(text, "fallback rag"),
            _ => panic!("expected text output"),
        }
    }

    #[tokio::test]
    async fn feedback_retriever_creates_feedback_node_and_edges() {
        let graph_db = Arc::new(MockGraphDB::new());
        graph_db
            .add_node(&TestNode {
                id: Uuid::new_v4().to_string(),
                kind: "Interaction".to_string(),
                node_set: None,
                text: Some("Q/A interaction".to_string()),
                created_at: Some(Utc::now().to_rfc3339()),
            })
            .await
            .unwrap();

        let llm = Arc::new(TestLlm {
            plain_responses: Mutex::new(VecDeque::new()),
            feedback_response: Some(FeedbackAnalysis {
                sentiment: "positive".to_string(),
                score: 0.75,
            }),
        });

        let retriever = FeedbackRetriever::new(graph_db.clone(), llm, Some(3), None);
        let output = retriever
            .get_completion(
                "Great answer",
                None,
                &SessionContext::default(),
                &SearchParams::default(),
            )
            .await
            .unwrap();

        match output {
            SearchOutput::Ack { message } => assert!(message.contains("Feedback stored")),
            _ => panic!("expected ack output"),
        }

        let (_nodes, edges) = graph_db.get_graph_data().await.unwrap();
        assert!(
            edges
                .iter()
                .any(|(_, _, relationship, _)| relationship == "HAS_FEEDBACK")
        );
    }

    #[tokio::test]
    async fn coding_rules_retriever_returns_rules_for_requested_set() {
        let graph_db = Arc::new(MockGraphDB::new());
        graph_db
            .add_node(&TestNode {
                id: Uuid::new_v4().to_string(),
                kind: "Rule".to_string(),
                node_set: Some("coding_agent_rules".to_string()),
                text: Some("Prefer explicit error handling".to_string()),
                created_at: None,
            })
            .await
            .unwrap();
        graph_db
            .add_node(&TestNode {
                id: Uuid::new_v4().to_string(),
                kind: "Rule".to_string(),
                node_set: Some("other_rules".to_string()),
                text: Some("Unrelated rule".to_string()),
                created_at: None,
            })
            .await
            .unwrap();

        let retriever = CodingRulesRetriever::new(graph_db, None);
        let output = retriever
            .get_completion(
                "coding_agent_rules",
                None,
                &SessionContext::default(),
                &SearchParams::default(),
            )
            .await
            .unwrap();

        match output {
            SearchOutput::Rules(rules) => {
                assert_eq!(rules.len(), 1);
                assert_eq!(rules[0].node_set, "coding_agent_rules");
                assert_eq!(rules[0].text, "Prefer explicit error handling");
            }
            _ => panic!("expected rules output"),
        }
    }

    #[test]
    fn feeling_lucky_prompt_contains_python_search_types() {
        use super::DEFAULT_FEELING_LUCKY_PROMPT;
        assert!(DEFAULT_FEELING_LUCKY_PROMPT.contains("expert query analyzer"));
        assert!(DEFAULT_FEELING_LUCKY_PROMPT.contains("GraphRAG system"));
        assert!(DEFAULT_FEELING_LUCKY_PROMPT.contains("SUMMARIES"));
        assert!(DEFAULT_FEELING_LUCKY_PROMPT.contains("CHUNKS"));
        assert!(DEFAULT_FEELING_LUCKY_PROMPT.contains("RAG_COMPLETION"));
        assert!(DEFAULT_FEELING_LUCKY_PROMPT.contains("GRAPH_COMPLETION"));
        assert!(DEFAULT_FEELING_LUCKY_PROMPT.contains("GRAPH_COMPLETION_COT"));
        assert!(DEFAULT_FEELING_LUCKY_PROMPT.contains("NATURAL_LANGUAGE"));
        assert!(DEFAULT_FEELING_LUCKY_PROMPT.contains("Your response MUST be a single word"));
    }

    #[test]
    fn parse_search_type_reads_code_as_the_code_search_type() {
        // Python's prompt names CODE; it is its own search type now, never
        // a stand-in for CODING_RULES.
        assert_eq!(
            FeelingLuckyRetriever::parse_search_type("CODE"),
            Some(SearchType::Code)
        );
        assert_eq!(
            FeelingLuckyRetriever::parse_search_type("coding rules"),
            Some(SearchType::CodingRules)
        );
    }

    #[tokio::test]
    async fn feeling_lucky_selects_graph_completion_when_llm_says_so() {
        let llm = Arc::new(TestLlm {
            plain_responses: Mutex::new(VecDeque::from(["GRAPH_COMPLETION".to_string()])),
            feedback_response: None,
        });

        let rag: SearchRetrieverRef = Arc::new(FixedRetriever {
            kind: SearchType::RagCompletion,
            text: "rag result".to_string(),
        });
        let graph: SearchRetrieverRef = Arc::new(FixedRetriever {
            kind: SearchType::GraphCompletion,
            text: "graph result".to_string(),
        });

        let retriever = FeelingLuckyRetriever::new(
            llm,
            HashMap::from([
                (SearchType::RagCompletion, rag),
                (SearchType::GraphCompletion, Arc::clone(&graph)),
            ]),
            Some(SearchType::RagCompletion),
            None,
        );

        let output = retriever
            .get_completion(
                "explain relationships",
                None,
                &SessionContext::default(),
                &SearchParams::default(),
            )
            .await
            .unwrap();
        match output {
            SearchOutput::Text(text) => assert_eq!(text, "graph result"),
            _ => panic!("expected text output"),
        }
    }

    /// Python's `select_search_type` excludes CODE (it needs a structured
    /// `code_query`): a selector answering CODE gets the fallback, even when
    /// a CODE retriever is in the pool.
    #[tokio::test]
    async fn feeling_lucky_never_selects_code() {
        let llm = Arc::new(TestLlm {
            plain_responses: Mutex::new(VecDeque::from(["CODE".to_string()])),
            feedback_response: None,
        });
        let rag: SearchRetrieverRef = Arc::new(FixedRetriever {
            kind: SearchType::RagCompletion,
            text: "rag result".to_string(),
        });
        let code: SearchRetrieverRef = Arc::new(FixedRetriever {
            kind: SearchType::Code,
            text: "code result".to_string(),
        });
        let retriever = FeelingLuckyRetriever::new(
            llm,
            HashMap::from([(SearchType::RagCompletion, rag), (SearchType::Code, code)]),
            Some(SearchType::RagCompletion),
            None,
        );
        let output = retriever
            .get_completion(
                "where is create_order called?",
                None,
                &SessionContext::default(),
                &SearchParams::default(),
            )
            .await
            .unwrap();
        match output {
            SearchOutput::Text(text) => assert_eq!(text, "rag result"),
            _ => panic!("expected text output"),
        }
    }

    /// `only_context` reaches the selected retriever's prompt, and one search
    /// asks the selector once: context and prompt come from the same pick even
    /// though the selector would answer differently the second time.
    #[tokio::test]
    async fn feeling_lucky_previews_the_selected_retrievers_prompt() {
        let llm = Arc::new(TestLlm {
            plain_responses: Mutex::new(VecDeque::from([
                "GRAPH_COMPLETION".to_string(),
                "RAG_COMPLETION".to_string(),
            ])),
            feedback_response: None,
        });
        let retriever = FeelingLuckyRetriever::new(
            Arc::clone(&llm) as Arc<dyn Llm>,
            HashMap::from([
                (
                    SearchType::RagCompletion,
                    Arc::new(FixedRetriever {
                        kind: SearchType::RagCompletion,
                        text: "rag prompt".to_string(),
                    }) as SearchRetrieverRef,
                ),
                (
                    SearchType::GraphCompletion,
                    Arc::new(FixedRetriever {
                        kind: SearchType::GraphCompletion,
                        text: "graph prompt".to_string(),
                    }) as SearchRetrieverRef,
                ),
            ]),
            Some(SearchType::RagCompletion),
            None,
        );

        let params = SearchParams::default();
        let context = retriever
            .get_context("who knows whom", &params)
            .await
            .unwrap();
        let messages = retriever
            .completion_messages(
                "who knows whom",
                &context,
                &SessionContext::default(),
                &params,
            )
            .await
            .unwrap()
            .expect("the selected retriever builds a prompt");

        assert_eq!(messages[1].content, "graph prompt");
        assert_eq!(
            llm.plain_responses.lock().unwrap().len(),
            1,
            "the selector must be asked once per search"
        );
    }

    /// The selected retriever's `only_context` output passes through (a
    /// GRAPH_REPORT pick answers its bare report), from the same pick.
    #[tokio::test]
    async fn feeling_lucky_forwards_the_selected_retrievers_context_output() {
        struct ReportStub;

        #[async_trait]
        impl SearchRetriever for ReportStub {
            fn search_type(&self) -> SearchType {
                SearchType::GraphReport
            }

            async fn get_context(
                &self,
                _query: &str,
                _params: &SearchParams,
            ) -> Result<SearchContext, SearchError> {
                Ok(vec![crate::types::SearchItem {
                    id: None,
                    score: None,
                    payload: serde_json::json!({ "report": "the report" }),
                }])
            }

            async fn get_completion(
                &self,
                _query: &str,
                _context: Option<SearchContext>,
                _session: &SessionContext,
                _params: &SearchParams,
            ) -> Result<SearchOutput, SearchError> {
                Ok(SearchOutput::Text("report and questions".to_string()))
            }

            async fn only_context_output(
                &self,
                _query: &str,
                _context: &SearchContext,
                _params: &SearchParams,
            ) -> Result<Option<SearchOutput>, SearchError> {
                Ok(Some(SearchOutput::Text("the report".to_string())))
            }
        }

        let llm = Arc::new(TestLlm {
            plain_responses: Mutex::new(VecDeque::from([
                "GRAPH_REPORT".to_string(),
                "RAG_COMPLETION".to_string(),
            ])),
            feedback_response: None,
        });
        let retriever = FeelingLuckyRetriever::new(
            Arc::clone(&llm) as Arc<dyn Llm>,
            HashMap::from([
                (
                    SearchType::RagCompletion,
                    Arc::new(FixedRetriever {
                        kind: SearchType::RagCompletion,
                        text: "rag prompt".to_string(),
                    }) as SearchRetrieverRef,
                ),
                (
                    SearchType::GraphReport,
                    Arc::new(ReportStub) as SearchRetrieverRef,
                ),
            ]),
            Some(SearchType::RagCompletion),
            None,
        );

        let params = SearchParams::default();
        let context = retriever.get_context("overview", &params).await.unwrap();
        let output = retriever
            .only_context_output("overview", &context, &params)
            .await
            .unwrap();

        assert!(
            matches!(&output, Some(SearchOutput::Text(text)) if text == "the report"),
            "{output:?}"
        );
        assert_eq!(
            llm.plain_responses.lock().unwrap().len(),
            1,
            "the selector must be asked once per search"
        );
    }
}
