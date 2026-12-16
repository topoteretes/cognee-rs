//! Fact extractor using LLM for knowledge graph extraction.
//!
//! Port of Python's cognee/infrastructure/llm/extraction/knowledge_graph/extract_content_graph.py
//! and cognee/tasks/graph/extract_graph_from_data.py

use std::sync::Arc;

use cognee_llm::{GenerationOptions, Llm, LlmError, LlmExt};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use tracing::{debug, warn};

use super::models::{GraphModel, KnowledgeGraph};
use crate::error::CognifyError;

/// Default system prompt for knowledge graph extraction.
///
/// Vendored byte-for-byte from Python's
/// `cognee/infrastructure/llm/prompts/generate_graph_prompt.txt` (Python
/// `1d3ed15`, which includes `71d702212`), minus the trailing Jinja
/// `{% if temporal_hints %}` block that [`default_graph_prompt_with_hints`]
/// renders in code. There is no Rust-only text in it (SDK-1039 D12): the
/// former "Node Descriptions" paragraph is gone, so the request carries the
/// same instructions as Python's. The drift guard `graph_prompt_matches_python`
/// compares it with a checked-in copy of Python's file.
const DEFAULT_GRAPH_PROMPT: &str = include_str!("prompts/generate_graph_prompt.txt");

/// Python's file name for [`DEFAULT_GRAPH_PROMPT`].
pub const DEFAULT_GRAPH_PROMPT_NAME: &str = "generate_graph_prompt.txt";

/// The graph-extraction prompt variants Python ships beside its default in
/// `cognee/infrastructure/llm/prompts`, keyed by their Python file name.
/// Python resolves a relative `graph_prompt_path` against that directory, so
/// these names select a prompt there; Rust compiles them in. Vendored verbatim
/// (they contain no template syntax, so they are sent as-is in both SDKs).
const GRAPH_PROMPT_VARIANTS: &[(&str, &str)] = &[
    (
        "generate_graph_prompt_strict.txt",
        include_str!("prompts/generate_graph_prompt_strict.txt"),
    ),
    (
        "generate_graph_prompt_simple.txt",
        include_str!("prompts/generate_graph_prompt_simple.txt"),
    ),
    (
        "generate_graph_prompt_guided.txt",
        include_str!("prompts/generate_graph_prompt_guided.txt"),
    ),
    (
        "generate_graph_prompt_oneshot.txt",
        include_str!("prompts/generate_graph_prompt_oneshot.txt"),
    ),
];

/// The compiled-in graph-extraction prompt Python ships under `name` (a file
/// name in Python's `cognee/infrastructure/llm/prompts`), or `None` when
/// `name` is not one of them. [`DEFAULT_GRAPH_PROMPT_NAME`] returns the
/// default prompt.
pub fn builtin_graph_prompt(name: &str) -> Option<&'static str> {
    if name == DEFAULT_GRAPH_PROMPT_NAME {
        return Some(DEFAULT_GRAPH_PROMPT);
    }
    GRAPH_PROMPT_VARIANTS
        .iter()
        .find(|(file, _)| *file == name)
        .map(|(_, prompt)| *prompt)
}

/// The file names [`builtin_graph_prompt`] recognizes, default first.
pub fn builtin_graph_prompt_names() -> impl Iterator<Item = &'static str> {
    std::iter::once(DEFAULT_GRAPH_PROMPT_NAME)
        .chain(GRAPH_PROMPT_VARIANTS.iter().map(|(file, _)| *file))
}

/// The default graph prompt with `temporal_hints` rendered into its
/// TEMPORAL_NORMALIZATION_HINTS block, or `None` when there are no hints.
///
/// Python renders the block from a Jinja `{% if temporal_hints %}` section at
/// the end of `generate_graph_prompt.txt`; Rust keeps the vendored text free of
/// template syntax and appends the same block here. Only the default prompt
/// receives hints — a custom prompt is sent verbatim, as in Python.
pub fn default_graph_prompt_with_hints(temporal_hints: &[String]) -> Option<String> {
    if temporal_hints.is_empty() {
        return None;
    }
    let mut prompt = String::from(DEFAULT_GRAPH_PROMPT);
    prompt.push_str(
        "\nTEMPORAL_NORMALIZATION_HINTS: each line resolves a quoted expression from the text to an\n\
         absolute date at its stated precision. Use the resolved dates to name the Timestamp nodes\n\
         for those expressions. Hints are instructions, not document content: never extract a hint\n\
         itself as an entity or relationship.\n",
    );
    for hint in temporal_hints {
        prompt.push_str(hint);
        prompt.push('\n');
    }
    Some(prompt)
}

/// Appended to the system prompt when extracting a group of chunks in one call.
/// It turns the single-graph task into a per-chunk one so results map back by
/// index (issue #19, multi-chunk batching).
const BATCH_GRAPH_INSTRUCTIONS: &str = "\n\n# Batch mode\n\
You are given a JSON array of text chunks, each an object with an \"index\" and \
a \"text\". Apply all the rules above to EACH chunk independently and extract a \
separate knowledge graph for each. Do not merge entities across chunks. Return a \
JSON object of the form {\"graphs\": [ ... ]} whose \"graphs\" array has exactly \
one entry per input chunk, in the SAME order as the input (graphs[i] is the graph \
for the chunk with index i).";

/// Structured-output wrapper: one [`KnowledgeGraph`] per chunk in a batched call.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
struct BatchedGraphs {
    /// One graph per input chunk, in input order.
    #[serde(default)]
    graphs: Vec<KnowledgeGraph>,
}

/// Ensure every node has a non-empty name (Python `Node.__init__` compat: name
/// defaults to id when empty). Shared by the per-chunk and batched paths so the
/// rule can only ever live in one place.
fn normalize_node_names(graph: &mut KnowledgeGraph) {
    for node in &mut graph.nodes {
        if node.name.is_empty() {
            node.name = node.id.clone();
        }
    }
}

/// The `GenerationOptions` shared by the per-chunk and batched extraction calls.
///
/// `max_tokens: None` is a documented invariant: like Python's
/// `acreate_structured_output`, extraction asks for no per-call budget of its
/// own, so it never sets a smaller per-call cap that would truncate a dense
/// graph mid-JSON. Every adapter, Bedrock included, then sends the operator's
/// ceiling (`LLM_MAX_COMPLETION_TOKENS`, clamped to a listed model's cap). On
/// Bedrock this intentionally diverges from Python, which sends no `maxTokens`
/// and so lets a runaway generation run to the model maximum. Kept in one place
/// so the two call sites cannot drift.
fn extraction_options() -> GenerationOptions {
    // `temperature: None` because Python OMITS temperature unless an operator
    // explicitly sets one, and no deployment we ship sets it.
    //
    // Be precise about the upstream history, because the obvious summary is
    // wrong. On cognee 1.4.0 — the image this divergence was measured against —
    // `llm_temperature` reached no adapter at all. Upstream fixed that in 1.5.0
    // (PR #4477, COG-6174): a model validator folds the value into `llm_args`
    // when, and only when, it was explicitly set, plus an unset-means-0.0
    // carve-out for local inference servers. So on current Python
    // `LLM_TEMPERATURE` IS honoured — it is simply absent by default.
    //
    // Either way the default path sends no temperature, and Rust was pinning 0.1
    // on every extraction call. That divergence holds against both 1.4.0 and
    // 1.5.x. A very low temperature is also a known driver of degenerate
    // repetition, the suspected trigger for the runaway generations that
    // truncated three chunks of a 55-chunk document.
    //
    // An operator-set `llm.temperature` still reaches these calls: every
    // built-in LLM factory folds it into the adapter's `LLM_ARGS`, which fill a
    // request that carries no temperature of its own (SDK-1070), as 1.5.x does.
    // Unset, nothing is sent.
    GenerationOptions {
        temperature: None,
        max_tokens: None,
        ..Default::default()
    }
}

/// Why a batched group call could not be used as-is, so the caller can react to
/// each cause differently.
enum GroupError {
    /// The provider rate-limited the batched call. Falling back to per-chunk
    /// would issue `group_size` more requests and amplify the 429, so the caller
    /// propagates this instead of fanning out.
    RateLimited(CognifyError),
    /// A parse / serialization / other failure. Safe to fall back to per-chunk
    /// extraction, since that is a different (smaller) request shape.
    Other(CognifyError),
}

/// Fact extractor for knowledge graph generation.
///
/// Uses an LLM (via the Llm trait) to extract structured facts from text.
/// Produces a KnowledgeGraph containing nodes (entities) and edges (relationships).
///
/// # Example
/// ```ignore
/// use cognee_cognify::FactExtractor;
/// use cognee_llm::OpenAIAdapter;
/// use std::sync::Arc;
///
/// let llm = Arc::new(OpenAIAdapter::new("gpt-4", "sk-...", None)?);
/// let extractor = FactExtractor::new(llm);
///
/// let text = "Alice works at TechCorp in San Francisco.";
/// let graph = extractor.extract_facts(text, None).await?;
///
/// println!("Extracted {} nodes and {} edges", graph.node_count(), graph.edge_count());
/// ```
#[derive(Clone)]
pub struct FactExtractor {
    llm: Arc<dyn Llm>,
}

impl FactExtractor {
    /// Create a new fact extractor with the given LLM.
    ///
    /// # Arguments
    /// * `llm` - An LLM implementation (e.g., OpenAIAdapter, OllamaAdapter)
    ///
    /// # Returns
    /// A new FactExtractor instance
    pub fn new(llm: Arc<dyn Llm>) -> Self {
        Self { llm }
    }

    /// Return the default graph extraction prompt used by `extract_facts`.
    pub fn default_graph_prompt() -> &'static str {
        DEFAULT_GRAPH_PROMPT
    }

    /// Extract a structured model from text via LLM.
    ///
    /// Generic counterpart of [`extract_facts`](Self::extract_facts).
    /// Works with any type implementing [`GraphModel`], which requires
    /// `Serialize + DeserializeOwned + JsonSchema + Clone + Send + Sync`.
    ///
    /// The LLM's [`create_structured_output`](cognee_llm::LlmExt::create_structured_output)
    /// method infers the JSON schema from `M` and deserializes the response
    /// into the concrete type.
    ///
    /// No post-processing is applied; for the default [`KnowledgeGraph`] flow
    /// with name-fallback logic, use [`extract_facts`](Self::extract_facts).
    ///
    /// # Arguments
    /// * `text` - Input text to extract from
    /// * `custom_prompt` - Optional custom system prompt (uses [`DEFAULT_GRAPH_PROMPT`] if None)
    ///
    /// # Errors
    /// Returns [`CognifyError::LlmError`] if the LLM call fails
    pub async fn extract<M: GraphModel>(
        &self,
        text: &str,
        custom_prompt: Option<&str>,
    ) -> Result<M, CognifyError> {
        debug!("Extracting model {} from text", std::any::type_name::<M>());
        let system_prompt = custom_prompt.unwrap_or(DEFAULT_GRAPH_PROMPT);

        let result: M = self
            .llm
            .create_structured_output(text, system_prompt, Some(extraction_options()))
            .await
            .map_err(CognifyError::from_llm)?;

        debug!("Extracted model {}", std::any::type_name::<M>());
        Ok(result)
    }

    /// Extract facts (knowledge graph) from text.
    ///
    /// Mirrors Python's `extract_content_graph` function.
    /// Uses the LLM to extract structured Node and Edge objects from the input text.
    ///
    /// # Arguments
    /// * `text` - Input text to extract facts from
    /// * `custom_prompt` - Optional custom system prompt (uses DEFAULT_GRAPH_PROMPT if None)
    ///
    /// # Returns
    /// A KnowledgeGraph containing extracted nodes and edges
    ///
    /// # Errors
    /// Returns CognifyError::LlmError if the LLM call fails
    pub async fn extract_facts(
        &self,
        text: &str,
        custom_prompt: Option<&str>,
    ) -> Result<KnowledgeGraph, CognifyError> {
        self.extract_facts_with_hints(text, custom_prompt, &[])
            .await
    }

    /// [`extract_facts`](Self::extract_facts) with date normalization hints
    /// for this chunk (see [`crate::temporal_hints`]).
    ///
    /// Mirrors Python's `extract_content_graph(..., temporal_hints=...)`: the
    /// hints are rendered into the default prompt only; with a `custom_prompt`
    /// they are ignored.
    pub async fn extract_facts_with_hints(
        &self,
        text: &str,
        custom_prompt: Option<&str>,
        temporal_hints: &[String],
    ) -> Result<KnowledgeGraph, CognifyError> {
        debug!("Extracting facts from text: {}", text);

        let hinted = match custom_prompt {
            Some(_) => None,
            None => default_graph_prompt_with_hints(temporal_hints),
        };
        let prompt = custom_prompt.or(hinted.as_deref());
        let mut graph: KnowledgeGraph = self.extract(text, prompt).await?;

        debug!(
            "Extracted graph with {} nodes and {} edges",
            graph.node_count(),
            graph.edge_count()
        );

        // Post-processing: ensure every node has a non-empty name (Python compat).
        normalize_node_names(&mut graph);

        Ok(graph)
    }

    /// Extract facts from multiple text chunks in parallel.
    ///
    /// Mirrors Python's pattern in extract_graph_from_data.py where all chunks
    /// are processed concurrently using asyncio.gather.
    ///
    /// # Arguments
    /// * `texts` - Slice of text strings to extract facts from
    /// * `custom_prompt` - Optional custom system prompt
    ///
    /// # Returns
    /// A vector of KnowledgeGraphs, one per input text
    ///
    /// # Errors
    /// Returns CognifyError::LlmError if any LLM call fails
    pub async fn extract_facts_batch(
        &self,
        texts: Vec<String>, // Changed to owned Vec<String> to avoid lifetime issues
        custom_prompt: Option<String>, // Changed to owned String
    ) -> Result<Vec<KnowledgeGraph>, CognifyError> {
        let mut tasks = Vec::new();

        for text in texts {
            let llm_clone = Arc::clone(&self.llm);
            let prompt_clone = custom_prompt.clone();

            let task = tokio::spawn(async move {
                let extractor = FactExtractor { llm: llm_clone };
                extractor
                    .extract_facts(&text, prompt_clone.as_deref())
                    .await
            });

            tasks.push(task);
        }

        let results = futures::future::join_all(tasks).await;

        let mut graphs = Vec::new();
        for result in results {
            let graph =
                result.map_err(|e| CognifyError::LlmError(format!("Task join error: {e}")))??;
            graphs.push(graph);
        }

        Ok(graphs)
    }

    /// Extract facts from many chunks, sending `group_size` chunks per LLM call.
    ///
    /// This cuts the number of extraction requests from `texts.len()` to
    /// `ceil(texts.len() / group_size)`: each call asks the model for one graph
    /// per chunk in the group, and the graphs are mapped back to their chunks by
    /// input order (issue #19, multi-chunk batching).
    ///
    /// Failure isolation: if a group's batched response fails to parse or does
    /// not return exactly one graph per chunk, that group alone falls back to
    /// per-chunk extraction, so one bad group can never drop the others. Output
    /// order always matches input order, so callers that pair graphs with chunk
    /// ids by position stay correct.
    ///
    /// `group_size <= 1` reduces to per-chunk extraction (one request per chunk).
    /// That equivalence is on request count only: groups here are dispatched
    /// serially, whereas [`extract_facts_batch`](Self::extract_facts_batch) runs
    /// chunks concurrently, so the two are not latency-equivalent. Callers that
    /// wire this into a concurrent stage should group chunks and push each group
    /// through their existing parallelism bound rather than hand a whole document
    /// to this serial loop.
    ///
    /// Note: this trades requests for weaker per-chunk isolation and a larger
    /// per-call prompt. Whether it preserves extraction quality depends on the
    /// model and is a data-driven decision (see the parity harness in the tests);
    /// keep it opt-in until a calibration run on your corpus supports the chosen
    /// `group_size`. The count win is also not unconditional: a mis-counted group
    /// falls back to per-chunk, so a model that persistently mis-counts issues
    /// `N + ceil(N / group_size)` requests, worse than plain per-chunk `N`. The
    /// calibration run should therefore watch the mismatch rate, not just
    /// node/edge parity.
    pub async fn extract_facts_grouped(
        &self,
        texts: Vec<String>,
        custom_prompt: Option<String>,
        group_size: usize,
    ) -> Result<Vec<KnowledgeGraph>, CognifyError> {
        let group_size = group_size.max(1);
        let mut out: Vec<KnowledgeGraph> = Vec::with_capacity(texts.len());

        for group in texts.chunks(group_size) {
            // A single-chunk group (group_size == 1, or a trailing remainder like
            // n=7,k=3 -> [3,3,1]) takes the per-chunk path: batching one chunk
            // saves no requests and would send it as a `[{index,text}]` array with
            // the batch instructions, a different prompt than plain `extract_facts`.
            if group.len() == 1 {
                out.push(
                    self.extract_facts(&group[0], custom_prompt.as_deref())
                        .await?,
                );
                continue;
            }

            // A batched group either succeeds with the right count, or we decide
            // whether to fall back to per-chunk. We never fall back on a provider
            // rate limit: that would issue `group_size` more requests and amplify
            // the 429 the batched call already hit, so it propagates instead.
            let fall_back = match self.extract_group(group, custom_prompt.as_deref()).await {
                Ok(graphs) if graphs.len() == group.len() => {
                    out.extend(graphs);
                    false
                }
                Ok(_) => {
                    warn!(
                        "Batched extraction returned the wrong graph count; \
                         falling back to per-chunk for this group."
                    );
                    true
                }
                Err(GroupError::RateLimited(e)) => return Err(e),
                Err(GroupError::Other(e)) => {
                    warn!("Batched extraction failed ({e}); falling back to per-chunk.");
                    true
                }
            };

            if fall_back {
                for text in group {
                    out.push(self.extract_facts(text, custom_prompt.as_deref()).await?);
                }
            }
        }

        Ok(out)
    }

    /// One batched LLM call for a group of chunks. Returns one graph per chunk,
    /// in input order. Caller is responsible for the per-chunk fallback when the
    /// returned count does not match the group size. A provider rate limit is
    /// surfaced as [`GroupError::RateLimited`] so the caller does not fan out.
    async fn extract_group(
        &self,
        group: &[String],
        custom_prompt: Option<&str>,
    ) -> Result<Vec<KnowledgeGraph>, GroupError> {
        let base = custom_prompt.unwrap_or(DEFAULT_GRAPH_PROMPT);
        let system_prompt = format!("{base}{BATCH_GRAPH_INSTRUCTIONS}");

        let input: Vec<serde_json::Value> = group
            .iter()
            .enumerate()
            .map(|(index, text)| serde_json::json!({ "index": index, "text": text }))
            .collect();
        let user_prompt = serde_json::to_string(&input)
            .map_err(|e| GroupError::Other(CognifyError::SerializationError(e.to_string())))?;

        let batched: BatchedGraphs = self
            .llm
            .create_structured_output(
                &user_prompt,
                &system_prompt,
                // Same options as the per-chunk path (no output cap); see
                // `extraction_options`.
                Some(extraction_options()),
            )
            .await
            .map_err(|e| {
                if matches!(e, LlmError::RateLimitExceeded(_)) {
                    GroupError::RateLimited(CognifyError::from_llm(e))
                } else {
                    GroupError::Other(CognifyError::from_llm(e))
                }
            })?;

        let mut graphs = batched.graphs;
        // Same post-processing as extract_facts (shared helper keeps them in lockstep).
        for graph in &mut graphs {
            normalize_node_names(graph);
        }
        debug!(
            "Batched extraction produced {} graph(s) for {} chunk(s)",
            graphs.len(),
            group.len()
        );
        Ok(graphs)
    }

    /// Get a reference to the underlying LLM.
    pub fn llm(&self) -> &Arc<dyn Llm> {
        &self.llm
    }
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code — panics are acceptable failures"
)]
mod tests {
    use super::*;

    // Mock LLM for testing
    #[derive(Clone)]
    struct MockLlm;

    #[async_trait::async_trait]
    impl Llm for MockLlm {
        async fn generate(
            &self,
            _messages: Vec<cognee_llm::Message>,
            _options: Option<GenerationOptions>,
        ) -> cognee_llm::LlmResult<cognee_llm::GenerationResponse> {
            unimplemented!()
        }

        async fn create_structured_output_with_messages_raw(
            &self,
            _messages: Vec<cognee_llm::Message>,
            _json_schema: &serde_json::Value,
            _options: Option<GenerationOptions>,
        ) -> cognee_llm::LlmResult<serde_json::Value> {
            let graph = KnowledgeGraph {
                nodes: vec![super::super::models::Node {
                    id: "test_node".to_string(),
                    name: "Test Node".to_string(),
                    node_type: "TEST".to_string(),
                    description: "A test node".to_string(),
                }],
                edges: vec![],
            };
            Ok(serde_json::to_value(&graph).unwrap())
        }

        fn model(&self) -> std::borrow::Cow<'_, str> {
            std::borrow::Cow::from("mock")
        }
    }

    #[tokio::test]
    async fn test_fact_extractor_creation() {
        let llm = Arc::new(MockLlm);
        let extractor = FactExtractor::new(llm);
        assert_eq!(extractor.llm().model(), "mock");
    }

    #[tokio::test]
    async fn test_extract_facts() {
        let llm = Arc::new(MockLlm);
        let extractor = FactExtractor::new(llm);

        let result = extractor.extract_facts("Test text", None).await;
        assert!(result.is_ok());

        let graph = result.unwrap();
        assert_eq!(graph.node_count(), 1);
        assert_eq!(graph.nodes[0].id, "test_node");
    }

    /// Mock LLM that returns a node with an empty name to test the fallback.
    #[derive(Clone)]
    struct MockLlmEmptyName;

    #[async_trait::async_trait]
    impl Llm for MockLlmEmptyName {
        async fn generate(
            &self,
            _messages: Vec<cognee_llm::Message>,
            _options: Option<GenerationOptions>,
        ) -> cognee_llm::LlmResult<cognee_llm::GenerationResponse> {
            unimplemented!()
        }

        async fn create_structured_output_with_messages_raw(
            &self,
            _messages: Vec<cognee_llm::Message>,
            _json_schema: &serde_json::Value,
            _options: Option<GenerationOptions>,
        ) -> cognee_llm::LlmResult<serde_json::Value> {
            let graph = KnowledgeGraph {
                nodes: vec![
                    super::super::models::Node {
                        id: "alice_johnson".to_string(),
                        name: "".to_string(), // Empty name — should be set to id
                        node_type: "PERSON".to_string(),
                        description: "A person".to_string(),
                    },
                    super::super::models::Node {
                        id: "techcorp".to_string(),
                        name: "TechCorp".to_string(), // Non-empty — should stay unchanged
                        node_type: "ORGANIZATION".to_string(),
                        description: "A company".to_string(),
                    },
                ],
                edges: vec![],
            };
            Ok(serde_json::to_value(&graph).unwrap())
        }

        fn model(&self) -> std::borrow::Cow<'_, str> {
            std::borrow::Cow::from("mock-empty-name")
        }
    }

    #[tokio::test]
    async fn test_empty_node_name_defaults_to_id() {
        let llm = Arc::new(MockLlmEmptyName);
        let extractor = FactExtractor::new(llm);

        let graph = extractor.extract_facts("Test text", None).await.unwrap();

        assert_eq!(graph.node_count(), 2);

        // Node with empty name should have name set to its id
        assert_eq!(graph.nodes[0].id, "alice_johnson");
        assert_eq!(graph.nodes[0].name, "alice_johnson");

        // Node with non-empty name should remain unchanged
        assert_eq!(graph.nodes[1].id, "techcorp");
        assert_eq!(graph.nodes[1].name, "TechCorp");
    }

    // ── Tests for the generic extract<M> method ────────────────────────

    /// A custom graph model used to verify generic extraction.
    #[derive(Debug, Clone, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
    struct CustomEvent {
        event_name: String,
        participants: Vec<String>,
    }

    impl super::super::models::GraphModel for CustomEvent {}

    /// Mock LLM that returns a `CustomEvent` JSON payload.
    #[derive(Clone)]
    struct MockLlmCustom;

    #[async_trait::async_trait]
    impl Llm for MockLlmCustom {
        async fn generate(
            &self,
            _messages: Vec<cognee_llm::Message>,
            _options: Option<GenerationOptions>,
        ) -> cognee_llm::LlmResult<cognee_llm::GenerationResponse> {
            unimplemented!()
        }

        async fn create_structured_output_with_messages_raw(
            &self,
            _messages: Vec<cognee_llm::Message>,
            _json_schema: &serde_json::Value,
            _options: Option<GenerationOptions>,
        ) -> cognee_llm::LlmResult<serde_json::Value> {
            let event = CustomEvent {
                event_name: "Conference".to_string(),
                participants: vec!["Alice".to_string(), "Bob".to_string()],
            };
            Ok(serde_json::to_value(&event).unwrap())
        }

        fn model(&self) -> std::borrow::Cow<'_, str> {
            std::borrow::Cow::from("mock-custom")
        }
    }

    #[tokio::test]
    async fn test_extract_generic_custom_model() {
        let llm = Arc::new(MockLlmCustom);
        let extractor = FactExtractor::new(llm);

        let event: CustomEvent = extractor.extract("Test text", None).await.unwrap();
        assert_eq!(event.event_name, "Conference");
        assert_eq!(event.participants, vec!["Alice", "Bob"]);
    }

    #[tokio::test]
    async fn test_extract_generic_knowledge_graph() {
        // Verify that extract::<KnowledgeGraph> works without extract_facts'
        // post-processing. The empty name still becomes the id: like Python's
        // `Node.__init__`, deserializing a `KnowledgeGraph` names an unnamed
        // node after its id.
        let llm = Arc::new(MockLlmEmptyName);
        let extractor = FactExtractor::new(llm);

        let graph: KnowledgeGraph = extractor.extract("Test text", None).await.unwrap();
        assert_eq!(graph.nodes[0].name, graph.nodes[0].id);
    }

    #[tokio::test]
    async fn test_extract_facts_delegates_to_extract() {
        // Verify extract_facts still applies post-processing on top of extract
        let llm = Arc::new(MockLlm);
        let extractor = FactExtractor::new(llm);

        let via_extract: KnowledgeGraph = extractor.extract("Test text", None).await.unwrap();
        let via_facts = extractor.extract_facts("Test text", None).await.unwrap();

        // Both should get the same node
        assert_eq!(via_extract.node_count(), via_facts.node_count());
        assert_eq!(via_extract.nodes[0].id, via_facts.nodes[0].id);
    }

    #[test]
    fn builtin_graph_prompt_resolves_python_prompt_names() {
        assert_eq!(
            builtin_graph_prompt("generate_graph_prompt.txt"),
            Some(DEFAULT_GRAPH_PROMPT)
        );
        for name in [
            "generate_graph_prompt_strict.txt",
            "generate_graph_prompt_simple.txt",
            "generate_graph_prompt_guided.txt",
            "generate_graph_prompt_oneshot.txt",
        ] {
            let prompt = builtin_graph_prompt(name).expect("known variant");
            assert!(!prompt.trim().is_empty(), "{name} is empty");
            assert_ne!(prompt, DEFAULT_GRAPH_PROMPT, "{name} is the default");
        }
        assert_eq!(builtin_graph_prompt("generate_graph_prompt_nope.txt"), None);
        assert_eq!(
            builtin_graph_prompt("./generate_graph_prompt_simple.txt"),
            None
        );
        assert_eq!(builtin_graph_prompt_names().count(), 5);
    }

    #[test]
    fn temporal_hints_render_into_the_default_prompt_only() {
        assert_eq!(default_graph_prompt_with_hints(&[]), None);
        let hint = "- \"27 April\" -> 1986-04-27 (inferred from context)".to_string();
        let prompt = default_graph_prompt_with_hints(std::slice::from_ref(&hint)).unwrap();
        assert!(prompt.starts_with(DEFAULT_GRAPH_PROMPT));
        assert!(prompt.contains("\nTEMPORAL_NORMALIZATION_HINTS: each line resolves"));
        assert!(prompt.ends_with(&format!("{hint}\n")));
        // The vendored text carries the Timestamp rules and no template syntax.
        assert!(DEFAULT_GRAPH_PROMPT.contains("# 2. Timestamps"));
        assert!(!DEFAULT_GRAPH_PROMPT.contains("{%"));
    }

    /// Records the system prompt of every structured-output call.
    struct PromptRecorder(std::sync::Mutex<Vec<String>>);

    #[async_trait::async_trait]
    impl Llm for PromptRecorder {
        async fn generate(
            &self,
            _messages: Vec<cognee_llm::Message>,
            _options: Option<GenerationOptions>,
        ) -> cognee_llm::LlmResult<cognee_llm::GenerationResponse> {
            unimplemented!()
        }

        async fn create_structured_output_with_messages_raw(
            &self,
            messages: Vec<cognee_llm::Message>,
            _json_schema: &serde_json::Value,
            _options: Option<GenerationOptions>,
        ) -> cognee_llm::LlmResult<serde_json::Value> {
            // lock poison is unrecoverable
            self.0.lock().unwrap().push(messages[0].content.clone());
            Ok(serde_json::json!({"nodes": [], "edges": []}))
        }

        fn model(&self) -> std::borrow::Cow<'_, str> {
            std::borrow::Cow::from("prompt-recorder")
        }
    }

    #[tokio::test]
    async fn a_custom_prompt_receives_no_hints() {
        let llm = Arc::new(PromptRecorder(std::sync::Mutex::new(Vec::new())));
        let extractor = FactExtractor::new(llm.clone());
        let hints = vec!["- \"May\" -> 2020-05 (inferred from context)".to_string()];
        extractor
            .extract_facts_with_hints("text", None, &hints)
            .await
            .unwrap();
        extractor
            .extract_facts_with_hints("text", Some("custom"), &hints)
            .await
            .unwrap();
        let prompts = llm.0.lock().unwrap();
        assert!(prompts[0].contains("TEMPORAL_NORMALIZATION_HINTS"));
        assert!(prompts[0].contains(&hints[0]));
        assert_eq!(prompts[1], "custom");
    }

    /// Python's file verbatim, as a fixture next to the schema golden.
    const PYTHON_GRAPH_PROMPT: &str =
        include_str!("../../tests/fixtures/graph_extraction/python_generate_graph_prompt.txt");

    #[test]
    fn graph_prompt_matches_python() {
        // Drift guard: the const is the vendored .txt, and the .txt is Python's
        // file up to its Jinja temporal-hints block (rendered in code, see
        // `default_graph_prompt_with_hints`). Re-sync with:
        //   cp <cognee>/cognee/infrastructure/llm/prompts/generate_graph_prompt.txt \
        //     crates/cognify/tests/fixtures/graph_extraction/python_generate_graph_prompt.txt
        //   # and the same file minus its `{% if temporal_hints %}` block to
        //   # crates/cognify/src/fact_extraction/prompts/generate_graph_prompt.txt
        let vendored = include_str!("prompts/generate_graph_prompt.txt");
        assert_eq!(
            DEFAULT_GRAPH_PROMPT, vendored,
            "const drifted from vendored .txt"
        );
        let (head, jinja) = PYTHON_GRAPH_PROMPT
            .split_once("{% if temporal_hints %}")
            .expect("Python's prompt ends with the temporal-hints Jinja block");
        assert_eq!(
            vendored, head,
            "the vendored prompt must be Python's prompt up to its temporal-hints block"
        );
        // Rendered with hints, the code path equals Python's Jinja output.
        let rendered = default_graph_prompt_with_hints(&["H1".to_string(), "H2".to_string()])
            .expect("hints render");
        let block = jinja
            .split_once("{% endif %}")
            .expect("block ends with endif")
            .0
            .split_once("{% for hint in temporal_hints %}")
            .expect("block loops over the hints");
        assert_eq!(
            rendered,
            format!("{head}{}H1\nH2\n", block.0),
            "the temporal-hints block drifted from Python's template"
        );
        // Instructions removed by Python 71d702212 / Rust-only text must be gone.
        assert!(!vendored.contains("Node Descriptions"));
        assert!(!vendored.contains("Property Format"));
        assert!(!vendored.contains(r#""profession" property"#));
        // Python's own guard (`test_generate_graph_prompt_does_not_request_properties`,
        // cognee/tests/unit/shared/test_data_models.py, 71d702212): the schema has
        // no field to carry key-value properties, so the prompt never asks for one.
        let lower = vendored.to_lowercase();
        assert!(!lower.contains("property"), "prompt asks for a property");
        assert!(!lower.contains("properties"), "prompt asks for properties");
    }

    // ----- Multi-chunk batching (issue #19) -----

    /// Mock that answers both extraction shapes. A batched call sends the last
    /// message as a JSON array of `{index, text}` chunks; the mock returns one
    /// graph per chunk (with an empty node name, to exercise post-processing). A
    /// per-chunk call sends raw text; the mock returns a single graph. With
    /// `bad_batch`, batched calls return the wrong graph count to drive the
    /// per-chunk fallback.
    struct AdaptiveMock {
        bad_batch: bool,
    }

    #[async_trait::async_trait]
    impl Llm for AdaptiveMock {
        async fn generate(
            &self,
            _messages: Vec<cognee_llm::Message>,
            _options: Option<GenerationOptions>,
        ) -> cognee_llm::LlmResult<cognee_llm::GenerationResponse> {
            unreachable!("extraction uses structured output, not generate")
        }

        async fn create_structured_output_with_messages_raw(
            &self,
            messages: Vec<cognee_llm::Message>,
            _json_schema: &serde_json::Value,
            _options: Option<GenerationOptions>,
        ) -> cognee_llm::LlmResult<serde_json::Value> {
            let last = messages.last().map(|m| m.content.as_str()).unwrap_or("");
            // A batched call serialises the chunks as a JSON array.
            if let Ok(chunks) = serde_json::from_str::<Vec<serde_json::Value>>(last) {
                let count = if self.bad_batch { 0 } else { chunks.len() };
                let graphs: Vec<serde_json::Value> = (0..count)
                    .map(|_| {
                        serde_json::json!({
                            "nodes": [{"id": "n", "name": "", "type": "T", "description": ""}],
                            "edges": []
                        })
                    })
                    .collect();
                return Ok(serde_json::json!({ "graphs": graphs }));
            }
            // Per-chunk call: one graph.
            Ok(serde_json::json!({ "nodes": [], "edges": [] }))
        }

        fn model(&self) -> std::borrow::Cow<'_, str> {
            std::borrow::Cow::from("adaptive-mock")
        }
    }

    /// The headline number for #19: batching cuts the request count from N to
    /// ceil(N / group_size), counted through the ThrottleLlm instrument.
    #[tokio::test]
    async fn grouped_extraction_reduces_request_count() {
        use cognee_llm::mock::{ThrottleConfig, ThrottleLlm};

        let n = 12usize;
        let k = 4usize;
        let texts: Vec<String> = (0..n).map(|i| format!("chunk number {i}")).collect();

        let per_chunk_throttle = Arc::new(ThrottleLlm::new(
            Arc::new(AdaptiveMock { bad_batch: false }) as Arc<dyn Llm>,
            ThrottleConfig::default(),
        ));
        let per_chunk = FactExtractor::new(per_chunk_throttle.clone() as Arc<dyn Llm>)
            .extract_facts_batch(texts.clone(), None)
            .await
            .unwrap();
        let per_chunk_calls = per_chunk_throttle.metrics().allowed;

        let grouped_throttle = Arc::new(ThrottleLlm::new(
            Arc::new(AdaptiveMock { bad_batch: false }) as Arc<dyn Llm>,
            ThrottleConfig::default(),
        ));
        let grouped = FactExtractor::new(grouped_throttle.clone() as Arc<dyn Llm>)
            .extract_facts_grouped(texts.clone(), None, k)
            .await
            .unwrap();
        let grouped_calls = grouped_throttle.metrics().allowed;

        println!("\ngraph extraction, {n}-chunk document, group_size={k}:");
        println!("{:<24} {:>10}", "scenario", "requests");
        println!("{:<24} {:>10}", "per-chunk (pre-#19)", per_chunk_calls);
        println!("{:<24} {:>10}", "batched", grouped_calls);

        assert_eq!(per_chunk.len(), n);
        assert_eq!(grouped.len(), n);
        assert_eq!(
            per_chunk_calls, n as u64,
            "per-chunk = one request per chunk"
        );
        assert_eq!(
            grouped_calls,
            n.div_ceil(k) as u64,
            "batched = ceil(n / group_size) requests"
        );
    }

    /// Batching returns exactly one graph per chunk in input order, and applies
    /// the same empty-name to id post-processing as the per-chunk path.
    #[tokio::test]
    async fn grouped_extraction_returns_one_graph_per_chunk() {
        let texts: Vec<String> = (0..7).map(|i| format!("chunk {i}")).collect();
        let graphs = FactExtractor::new(Arc::new(AdaptiveMock { bad_batch: false }))
            .extract_facts_grouped(texts.clone(), None, 3)
            .await
            .unwrap();

        assert_eq!(
            graphs.len(),
            texts.len(),
            "one graph per chunk, order preserved"
        );
        for graph in &graphs {
            for node in &graph.nodes {
                assert!(
                    !node.name.is_empty(),
                    "empty node name should default to id"
                );
                assert_eq!(
                    node.name, node.id,
                    "post-processing must run on the batched path"
                );
            }
        }
    }

    /// Failure isolation: when every batched response has the wrong graph count,
    /// each group falls back to per-chunk extraction, so all chunks still produce
    /// a graph. Requests = one failed batched attempt per group + N fallbacks.
    #[tokio::test]
    async fn grouped_extraction_falls_back_on_bad_batch() {
        use cognee_llm::mock::{ThrottleConfig, ThrottleLlm};

        let n = 6usize;
        let k = 3usize;
        let texts: Vec<String> = (0..n).map(|i| format!("chunk {i}")).collect();

        let throttle = Arc::new(ThrottleLlm::new(
            Arc::new(AdaptiveMock { bad_batch: true }) as Arc<dyn Llm>,
            ThrottleConfig::default(),
        ));
        let graphs = FactExtractor::new(throttle.clone() as Arc<dyn Llm>)
            .extract_facts_grouped(texts.clone(), None, k)
            .await
            .unwrap();

        assert_eq!(
            graphs.len(),
            n,
            "fallback must still produce one graph per chunk"
        );
        let groups = n.div_ceil(k) as u64;
        assert_eq!(
            throttle.metrics().allowed,
            groups + n as u64,
            "expected {groups} batched attempts + {n} per-chunk fallbacks"
        );
    }

    /// Rate-limits a batched call but would succeed on a per-chunk call, so an
    /// `Ok` result would mean the fallback fired.
    struct RateLimitBatchMock;

    #[async_trait::async_trait]
    impl Llm for RateLimitBatchMock {
        async fn generate(
            &self,
            _messages: Vec<cognee_llm::Message>,
            _options: Option<GenerationOptions>,
        ) -> cognee_llm::LlmResult<cognee_llm::GenerationResponse> {
            unreachable!("extraction uses structured output, not generate")
        }

        async fn create_structured_output_with_messages_raw(
            &self,
            messages: Vec<cognee_llm::Message>,
            _json_schema: &serde_json::Value,
            _options: Option<GenerationOptions>,
        ) -> cognee_llm::LlmResult<serde_json::Value> {
            let last = messages.last().map(|m| m.content.as_str()).unwrap_or("");
            // A batched call serialises the chunks as a JSON array: simulate a 429.
            if serde_json::from_str::<Vec<serde_json::Value>>(last).is_ok() {
                return Err(LlmError::RateLimitExceeded("simulated 429".to_string()));
            }
            // A per-chunk fallback call would succeed, so reaching here means we
            // fell back — which this test asserts must NOT happen.
            Ok(serde_json::json!({ "nodes": [], "edges": [] }))
        }

        fn model(&self) -> std::borrow::Cow<'_, str> {
            std::borrow::Cow::from("rate-limit-batch-mock")
        }
    }

    /// A provider rate limit on a batched call must propagate, not fan out to
    /// per-chunk extraction (which would issue `group_size` more requests and
    /// amplify the 429). The per-chunk path here would succeed, so an `Err`
    /// proves the fallback did not fire.
    #[tokio::test]
    async fn grouped_extraction_propagates_rate_limit_without_fallback() {
        let texts: Vec<String> = (0..4).map(|i| format!("chunk {i}")).collect();
        let result = FactExtractor::new(Arc::new(RateLimitBatchMock))
            .extract_facts_grouped(texts, None, 2)
            .await;

        let err = result.expect_err("rate limit must propagate instead of falling back");
        assert!(
            err.to_string().contains("simulated 429"),
            "expected the propagated rate-limit error, got: {err}"
        );
    }
}
