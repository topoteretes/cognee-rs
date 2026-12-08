//! Hybrid-retrieval retriever ([`HybridRetriever`], `SearchType::HybridCompletion`).
//!
//! Port of Python cognee's `cognee/modules/retrieval/hybrid_retriever.py` and
//! `cognee/modules/retrieval/hybrid/*.py`. The retriever fuses three lanes into
//! a single completion context: a chunk lane that merges the vector
//! `DocumentChunk_text` / `TextSummary_text` channels via Reciprocal Rank
//! Fusion (RRF, with optional importance-weight boosting), an entity lane, and a
//! standalone-facts lane. (Python dropped its per-query BM25 channel from the
//! chunk lane in SDK-322; so does this port.)
//!
//! [`HybridRetriever`] implements the crate's `SearchRetriever` trait and is
//! wired to `SearchType::HybridCompletion`; the chunk-ranking spine lives in the
//! private submodules below and is orchestrated via [`retrieve_hybrid_chunks`].

mod budget;
mod candidates;
mod chunks;
mod context;
mod entities;
mod external_metadata;
mod facts;
mod merge;
mod overflow;
mod pairs;
mod ranking;

use crate::utils::results;

pub(crate) use candidates::{FactCandidates, HybridCandidates, HybridView};
pub(crate) use chunks::{
    DLT_ROW_TYPE, HybridChunksResult, chunk_collections, has_dlt_rows,
    retrieve_hybrid_chunks_personalized, search_collection, search_collections,
};
pub(crate) use context::extract_used_ids;
pub(crate) use entities::{build_entities, format_entities};
pub(crate) use external_metadata::project_external_metadata;
pub(crate) use facts::{edge_rank_by_id, format_facts};
pub(crate) use results::{payload_matches_node_filter, result_id};

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{Value, json};
use tracing::{debug, warn};
use uuid::Uuid;

use cognee_embedding::EmbeddingEngine;
use cognee_graph::{GraphDBTrait, NodeTruthState};
use cognee_llm::{GenerationOptions, Llm, Message};
use cognee_session::SessionContext;
use cognee_truth_subspace::align::query_coords;
use cognee_truth_subspace::{DEFAULT_K, load_centroids, pad_coords};
use cognee_vector::VectorDB;

use self::budget::{context_budget_chars, graph_budget_chars, section_cost, take_blocks_within};
use self::context::{format_hybrid_context, format_passages, format_passages_within_budget};
use self::entities::{ENTITIES_SECTION_HEADER, format_entity};
pub(crate) use self::entities::{EdgeBullet, EntityResult};
use self::facts::{FACTS_SECTION_HEADER, FactResult, fact_bullets};
use self::ranking::{ChunkLaneFusion, DEFAULT_SUMMARY_LANE_WEIGHT, SUMMARY_LANE_WEIGHT_RANGE};
use crate::retrievers::SearchRetriever;
use crate::types::{
    SearchContext, SearchError, SearchItem, SearchOutput, SearchParams, SearchType,
};
use crate::user_preferences::{ActivePreferences, guidance_from, load_for_search};
use crate::utils::{
    DEFAULT_HYBRID_USER_PROMPT_TEMPLATE, EMPTY_GRAPH_MESSAGE, HYBRID_SMALL_WINDOW_SYSTEM_PROMPT,
    HYBRID_SMALL_WINDOW_USER_PROMPT_TEMPLATE, build_messages_with_history, render_user_prompt,
    resolve_system_prompt, skip_completion_on_empty_context,
};

/// Top-k for the chunks/entities/facts lanes when neither a per-lane knob nor
/// `top_k` is supplied — Python's `HybridRetriever.__init__` default.
const DEFAULT_TOP_K: usize = 5;
/// Ceiling a request-level `top_k` is clamped to before it feeds the lanes.
///
/// Port of `_hybrid_lane_top_k` / `DEFAULT_HYBRID_LANE_TOP_K`
/// (`get_search_type_retriever_instance.py:41-51`): Python caps it "so default
/// context stays small" — `cognee.search()` defaults `top_k` to 15, so every
/// default Python search runs 10 per lane. An explicit per-lane knob is not
/// capped.
const DEFAULT_HYBRID_LANE_TOP_K: usize = 10;

/// Resolve one lane's top-k: per-lane knob, else `top_k` capped at
/// [`DEFAULT_HYBRID_LANE_TOP_K`], else the constructor default.
fn lane_top_k(lane_knob: Option<usize>, top_k: Option<usize>, default: usize) -> usize {
    lane_knob
        .or(top_k.map(|top_k| top_k.min(DEFAULT_HYBRID_LANE_TOP_K)))
        .unwrap_or(default)
}
/// Default max edges expanded per entity (`HybridRetriever.__init__`).
const DEFAULT_MAX_EDGES_PER_ENTITY: usize = 10;
/// Default number of global-context bucket summaries to prepend.
const DEFAULT_GLOBAL_CONTEXT_INDEX_TOP_K: usize = 3;
/// Default node-name filter operator.
const DEFAULT_NODE_NAME_FILTER_OPERATOR: &str = "OR";

/// Resolve the chunk-lane fusion for one request.
///
/// `chunk_lane_fusion` selects the strategy (`"relative_score"`, the default,
/// or `"reciprocal_rank"` for Python's rank-only RRF) and `summary_lane_weight`
/// tunes the former. An unrecognised strategy name is logged and ignored rather
/// than failing the search — a knob nobody can spell must not cost an answer.
/// A weight sent alongside `"reciprocal_rank"` is inert, because rank-only
/// fusion has no score to weight.
///
/// The weight is clamped to [`SUMMARY_LANE_WEIGHT_RANGE`] and the clamp is
/// logged, for the same reason an unknown strategy name is: a mis-set knob is
/// reported, not obeyed and not fatal. A negative weight would make a *better*
/// summary hit lower the pair's score, and an enormous one would erase the chunk
/// lane altogether — neither is a ranking anybody meant to ask for. (JSON cannot
/// carry NaN or infinity, so only finite values ever arrive here; `clamp` would
/// panic on a NaN bound, never on a NaN input against finite bounds, and a NaN
/// input is unreachable.)
fn chunk_lane_fusion(params: &SearchParams) -> ChunkLaneFusion {
    let summary_lane_weight = match params.summary_lane_weight {
        None => DEFAULT_SUMMARY_LANE_WEIGHT,
        Some(weight) => {
            let clamped = weight.clamp(
                *SUMMARY_LANE_WEIGHT_RANGE.start(),
                *SUMMARY_LANE_WEIGHT_RANGE.end(),
            );
            if clamped != weight {
                debug!(
                    "summary_lane_weight {weight} is outside {:?}; using {clamped}",
                    SUMMARY_LANE_WEIGHT_RANGE
                );
            }
            clamped
        }
    };
    let relative = ChunkLaneFusion::RelativeScore {
        summary_lane_weight,
    };
    match params.chunk_lane_fusion.as_deref() {
        None | Some("relative_score") => relative,
        Some("reciprocal_rank") => ChunkLaneFusion::ReciprocalRank,
        Some(unknown) => {
            debug!("unknown chunk_lane_fusion {unknown:?}; using relative_score");
            relative
        }
    }
}

const ENTITY_DATA_TYPE: &str = "Entity";
const ENTITY_FIELD: &str = "name";
const ENTITY_COLLECTION: (&str, &str) = (ENTITY_DATA_TYPE, ENTITY_FIELD);
const ENTITY_COLLECTIONS_WITH_DLT: &[(&str, &str)] = &[
    ENTITY_COLLECTION,
    ("DltColumn", "properties"),
    ("SchemaTable", "name"),
    ("SchemaRelationship", "name"),
];
const EDGE_TYPE_DATA_TYPE: &str = "EdgeType";
const EDGE_TYPE_FIELD: &str = "relationship_name";

fn entity_collections(include_dlt_rows: bool) -> &'static [(&'static str, &'static str)] {
    if include_dlt_rows {
        ENTITY_COLLECTIONS_WITH_DLT
    } else {
        &[ENTITY_COLLECTION]
    }
}

/// The HYBRID_COMPLETION context budget and overflow handling (the
/// `search.hybrid` settings).
#[derive(Debug, Clone, PartialEq)]
pub struct HybridBudget {
    /// Overrides the window the budget is computed from.
    ///
    /// `None` — the normal case — budgets against whatever the LLM adapter
    /// reports as its context length, which is the number that is actually
    /// true. The override exists because that number is a property of a model
    /// file and a runtime, so it is exactly the kind of thing that is wrong on
    /// somebody's device, and because comparing a budgeted answer against an
    /// unbudgeted one on the same build is the only honest way to tell whether
    /// the budgeting helped. `Some(0)` turns the budget off entirely.
    pub max_context_tokens: Option<u32>,
    /// Summarize overflow passages with the answering model, at query time,
    /// instead of dropping them.
    pub summarize_overflow: bool,
    /// How many passages go into one summarization call (`1` is a call each).
    pub summarize_batch: usize,
    /// A JSON object mapping chunk id → summary sentence. `None` means no
    /// precomputed overflow summaries: a passage that does not fit is simply
    /// left out, which is the behaviour this is being measured against.
    pub overflow_summary_file: Option<std::path::PathBuf>,
}

impl Default for HybridBudget {
    fn default() -> Self {
        Self {
            max_context_tokens: None,
            summarize_overflow: false,
            summarize_batch: 1,
            overflow_summary_file: None,
        }
    }
}

/// Completion retriever fusing the chunk lane (P1-07) and the entity/facts lane
/// (P1-08) into a single `SearchType::HybridCompletion` retriever.
///
/// Port of Python's `HybridRetriever` (`hybrid_retriever.py`). Embeds the query
/// once, runs the chunk lane and the entity/facts lane concurrently, tags each
/// lane's output with a `"kind"` payload discriminator, and renders the
/// sectioned prompt context Python feeds the LLM.
///
/// **Truth-subspace (`use_truth_weight`):** live as of Phase 2 (P2-07) — when
/// set and exactly one dataset is in scope, the chunk lane is re-ranked by
/// truth-subspace alignment; it fails open to baseline ranking on any error and
/// stays default-off. **Global-context (`include_global_context_index` /
/// `global_context_index_top_k`):** prepends the persisted global-context
/// index when requested, without charging it to the hybrid lane budget.
pub struct HybridRetriever {
    vector_db: Arc<dyn VectorDB>,
    embedding_engine: Arc<dyn EmbeddingEngine>,
    graph_db: Arc<dyn GraphDBTrait>,
    llm: Arc<dyn Llm>,
    chunks_top_k: usize,
    entities_top_k: usize,
    facts_top_k: usize,
    max_edges_per_entity: usize,
    text_summaries_top_k: Option<usize>,
    use_importance_weight: bool,
    // Live as of Phase 2 (P2-07); default-off, fails open to baseline ranking.
    use_truth_weight: bool,
    include_global_context_index: bool,
    global_context_index_top_k: usize,
    node_name: Option<Vec<String>>,
    node_name_filter_operator: String,
    system_prompt: Option<String>,
    system_prompt_path: Option<String>,
    user_prompt_template: Option<String>,
    generation_options: Option<GenerationOptions>,
    budget: HybridBudget,
}

/// The resolved settings of one hybrid fetch: how many results each lane
/// fetches and how it ranks and filters them.
#[derive(Debug, Clone)]
pub(crate) struct HybridLanes {
    pub chunks_top_k: usize,
    pub entities_top_k: usize,
    pub facts_top_k: usize,
    pub max_edges_per_entity: usize,
    pub text_summaries_top_k: Option<usize>,
    pub use_importance_weight: bool,
    pub use_truth_weight: bool,
    pub include_external_metadata: bool,
    pub external_metadata_keys: Vec<String>,
    pub node_name: Option<Vec<String>>,
    pub node_name_filter_operator: String,
    pub fusion: ChunkLaneFusion,
}

impl HybridLanes {
    /// Merge the two retrievals of a session turn (the raw question and its
    /// conversational rewrite) with each kind capped at this fetch's lane
    /// size: chunks at `chunks_top_k`, entities at `entities_top_k`, facts at
    /// `facts_top_k`. Port of Python's `HybridRetriever.merge_retrieved_objects`
    /// (`hybrid_retriever.py:411`), which merges at the retriever's own
    /// `chunks_top_k` / `entities_top_k` / `facts_top_k`. A lane that failed
    /// open (`None`) merges as empty, so the other lane is kept as is.
    ///
    /// Shared by plain hybrid (lanes from [`HybridRetriever::resolve_lanes`])
    /// and TEMPORAL (lanes from its `top_k` / `candidate_top_k`), so each
    /// merges at the sizes its own fetch used.
    pub(crate) fn merge_lanes(
        &self,
        raw: Option<SearchContext>,
        conversational: Option<SearchContext>,
    ) -> SearchContext {
        merge::merge_hybrid_results(
            raw.unwrap_or_default(),
            conversational.unwrap_or_default(),
            &merge::ChannelLimits {
                chunks: self.chunks_top_k,
                entities: self.entities_top_k,
                facts: self.facts_top_k,
            },
        )
    }
}

impl HybridRetriever {
    /// Set the context budget and overflow handling (`search.hybrid`).
    #[must_use]
    pub fn with_budget(mut self, budget: HybridBudget) -> Self {
        self.budget = budget;
        self
    }

    #[allow(clippy::too_many_arguments)]
    pub fn new(
        vector_db: Arc<dyn VectorDB>,
        embedding_engine: Arc<dyn EmbeddingEngine>,
        graph_db: Arc<dyn GraphDBTrait>,
        llm: Arc<dyn Llm>,
        chunks_top_k: Option<usize>,
        entities_top_k: Option<usize>,
        facts_top_k: Option<usize>,
        max_edges_per_entity: Option<usize>,
        text_summaries_top_k: Option<usize>,
        use_importance_weight: Option<bool>,
        use_truth_weight: Option<bool>,
        include_global_context_index: Option<bool>,
        global_context_index_top_k: Option<usize>,
        node_name: Option<Vec<String>>,
        node_name_filter_operator: Option<String>,
        system_prompt: Option<String>,
        system_prompt_path: Option<String>,
        user_prompt_template: Option<String>,
        generation_options: Option<GenerationOptions>,
    ) -> Self {
        Self {
            vector_db,
            embedding_engine,
            graph_db,
            llm,
            chunks_top_k: chunks_top_k.unwrap_or(DEFAULT_TOP_K),
            entities_top_k: entities_top_k.unwrap_or(DEFAULT_TOP_K),
            facts_top_k: facts_top_k.unwrap_or(DEFAULT_TOP_K),
            max_edges_per_entity: max_edges_per_entity.unwrap_or(DEFAULT_MAX_EDGES_PER_ENTITY),
            text_summaries_top_k,
            use_importance_weight: use_importance_weight.unwrap_or(true),
            use_truth_weight: use_truth_weight.unwrap_or(false),
            include_global_context_index: include_global_context_index.unwrap_or(false),
            global_context_index_top_k: global_context_index_top_k
                .unwrap_or(DEFAULT_GLOBAL_CONTEXT_INDEX_TOP_K),
            node_name,
            node_name_filter_operator: node_name_filter_operator
                .unwrap_or_else(|| DEFAULT_NODE_NAME_FILTER_OPERATOR.to_string()),
            system_prompt,
            system_prompt_path,
            user_prompt_template,
            generation_options,
            budget: HybridBudget::default(),
        }
    }

    /// Resolve the lane settings of one HYBRID_COMPLETION request.
    ///
    /// Three-layer resolution for the top-k family: request knob -> capped
    /// `top_k` -> constructor default (see [`lane_top_k`]).
    fn resolve_lanes(&self, params: &SearchParams) -> HybridLanes {
        HybridLanes {
            chunks_top_k: lane_top_k(params.chunks_top_k, params.top_k, self.chunks_top_k),
            entities_top_k: lane_top_k(params.entities_top_k, params.top_k, self.entities_top_k),
            facts_top_k: lane_top_k(params.facts_top_k, params.top_k, self.facts_top_k),
            text_summaries_top_k: params.text_summaries_top_k.or(self.text_summaries_top_k),
            ..self.shared_lanes(params)
        }
    }

    /// The lane settings that do not size a lane: the request's knob, else
    /// the constructor's. The top-k fields carry the constructor defaults for
    /// the caller to replace (plain hybrid in [`Self::resolve_lanes`], TEMPORAL
    /// from its own `top_k` / `candidate_top_k`), and `text_summaries_top_k`
    /// is unset.
    pub(crate) fn shared_lanes(&self, params: &SearchParams) -> HybridLanes {
        HybridLanes {
            chunks_top_k: self.chunks_top_k,
            entities_top_k: self.entities_top_k,
            facts_top_k: self.facts_top_k,
            max_edges_per_entity: params
                .max_edges_per_entity
                .unwrap_or(self.max_edges_per_entity),
            text_summaries_top_k: None,
            use_importance_weight: params
                .use_importance_weight
                .unwrap_or(self.use_importance_weight),
            use_truth_weight: params.use_truth_weight.unwrap_or(self.use_truth_weight),
            include_external_metadata: params.include_external_metadata.unwrap_or(false),
            external_metadata_keys: params.external_metadata_keys.clone().unwrap_or_default(),
            node_name: params.node_name.clone().or_else(|| self.node_name.clone()),
            node_name_filter_operator: params
                .node_name_filter_operator
                .clone()
                .unwrap_or_else(|| self.node_name_filter_operator.clone()),
            fusion: chunk_lane_fusion(params),
        }
    }

    /// Everything the lanes find for `query`, uncut.
    ///
    /// Port of Python's `_fetch_candidates` (`hybrid_retriever.py`). The cut
    /// and the fact selection happen in [`HybridCandidates::finalize`]: plain
    /// hybrid cuts to its own limits right away; a retriever that reorders the
    /// candidates first (the TEMPORAL rerank) cuts afterwards. Embeds the query
    /// once and runs the chunk lane and the entity/facts lane concurrently.
    pub(crate) async fn fetch_candidates(
        &self,
        query: &str,
        lanes: &HybridLanes,
        dataset_id: Option<Uuid>,
        preferences: &ActivePreferences,
        personal_influence: f64,
    ) -> Result<HybridCandidates, SearchError> {
        let include_dlt_rows = has_dlt_rows(self.vector_db.as_ref()).await?;
        self.fetch_candidates_with_dlt(
            query,
            lanes,
            dataset_id,
            include_dlt_rows,
            preferences,
            personal_influence,
        )
        .await
    }

    pub(crate) async fn fetch_candidates_with_dlt(
        &self,
        query: &str,
        lanes: &HybridLanes,
        dataset_id: Option<Uuid>,
        include_dlt_rows: bool,
        preferences: &ActivePreferences,
        personal_influence: f64,
    ) -> Result<HybridCandidates, SearchError> {
        let node_name = lanes.node_name.as_deref();
        let node_name_filter_operator = lanes.node_name_filter_operator.as_str();

        // Embed the query once and share the vector across both lanes.
        let embeddings = self.embedding_engine.embed_query(query).await?;
        let query_vector = embeddings.into_iter().next().ok_or_else(|| {
            SearchError::InvalidInput("embedding engine returned no vectors".to_string())
        })?;

        // Build the truth-subspace context (default-off; fails open to baseline).
        let (q_coords, truth_state_by_id, current_truth_epoch) = self
            .build_truth_context(
                lanes.use_truth_weight,
                lanes.chunks_top_k,
                &query_vector,
                dataset_id,
                node_name,
                node_name_filter_operator,
                include_dlt_rows,
            )
            .await;

        let (chunk_result, (entities, fact_candidates)) = tokio::try_join!(
            retrieve_hybrid_chunks_personalized(
                &self.vector_db,
                lanes.chunks_top_k,
                lanes.text_summaries_top_k,
                node_name,
                node_name_filter_operator,
                lanes.fusion,
                lanes.use_importance_weight,
                &query_vector,
                include_dlt_rows,
                lanes.use_truth_weight,
                q_coords.as_deref(),
                truth_state_by_id.as_ref(),
                current_truth_epoch,
                (!preferences.weights.is_empty()).then_some(&preferences.weights),
                personal_influence,
            ),
            self.retrieve_entities_and_facts(
                &query_vector,
                lanes.entities_top_k,
                lanes.facts_top_k,
                lanes.max_edges_per_entity,
                node_name,
                node_name_filter_operator,
                include_dlt_rows,
            ),
        )?;

        let HybridChunksResult {
            mut chunks,
            chunk_summaries,
        } = chunk_result;
        project_external_metadata(
            &mut chunks,
            lanes.include_external_metadata,
            &lanes.external_metadata_keys,
        );
        Ok(HybridCandidates {
            chunks,
            chunk_summaries,
            entities,
            fact_candidates,
        })
    }

    /// The vector store the lanes search (TEMPORAL's window expansion reads
    /// chunk rows from it by id).
    pub(crate) fn vector_db(&self) -> &Arc<dyn VectorDB> {
        &self.vector_db
    }

    /// The graph the entity lane reads.
    pub(crate) fn graph_db(&self) -> &Arc<dyn GraphDBTrait> {
        &self.graph_db
    }

    /// Entity/facts lane: the Rust equivalent of Python's
    /// `_retrieve_entities_and_facts` (`hybrid_retriever.py:157-201`). Runs the
    /// `Entity_name` search (node filter applied) and the
    /// `EdgeType_relationship_name` search (node filter NOT applied)
    /// concurrently and builds ranked entity edge bullets scoped to the
    /// requested node set. Returns the entities and the [`FactCandidates`]; the
    /// facts themselves are selected by [`HybridCandidates::finalize`] once the
    /// caller knows which entities it shows.
    ///
    /// An `Entity_name` search failure is not fatal: Python's `search_entities`
    /// logs it and continues without entities (`entities.py:17-40`), which in
    /// turn hands the entity lane's edge budget to the facts lane.
    #[allow(clippy::too_many_arguments)]
    async fn retrieve_entities_and_facts(
        &self,
        query_vector: &[f32],
        entities_top_k: usize,
        facts_top_k: usize,
        max_edges_per_entity: usize,
        node_name: Option<&[String]>,
        node_name_filter_operator: &str,
        include_dlt_rows: bool,
    ) -> Result<(Vec<EntityResult>, FactCandidates), SearchError> {
        let max_ranked_bullets = entities_top_k.saturating_mul(max_edges_per_entity);
        let edge_limit = max_ranked_bullets.saturating_add(facts_top_k);

        let entity_future = search_collections(
            &self.vector_db,
            entity_collections(include_dlt_rows),
            None,
            query_vector,
            entities_top_k,
            node_name,
            node_name_filter_operator,
        );
        // Python passes `apply_node_filter=False` for the edge lane
        // (`hybrid_retriever.py:173-182`); the Rust equivalent is `node_name=None`.
        let edge_future = search_collection(
            &self.vector_db,
            EDGE_TYPE_DATA_TYPE,
            EDGE_TYPE_FIELD,
            query_vector,
            edge_limit,
            None,
            DEFAULT_NODE_NAME_FILTER_OPERATOR,
        );

        let (entity_result, edge_result) = tokio::join!(entity_future, edge_future);
        let entity_hits = entity_result.unwrap_or_else(|error| {
            warn!(%error, "Entity_name search failed; continuing without entities");
            Vec::new()
        });
        let edge_hits = edge_result?;

        let (entities, reachable_ids) = build_entities(
            self.graph_db.as_ref(),
            &entity_hits,
            max_edges_per_entity,
            &edge_rank_by_id(&edge_hits),
            node_name,
            node_name_filter_operator,
        )
        .await;

        Ok((
            entities,
            FactCandidates {
                edge_hits,
                reachable_edge_type_ids: reachable_ids,
                node_scoped: node_name.is_some_and(|names| !names.is_empty()),
                facts_top_k,
                entity_edge_budget: max_ranked_bullets,
            },
        ))
    }

    /// Truth-subspace alignment context for the chunk lane (Python
    /// `_build_truth_context`, `hybrid_retriever.py:110-143`).
    ///
    /// Returns `(q_coords, truth_state_by_id, current_truth_epoch)`. All three
    /// are `None` when the truth weight is off, no single dataset is in scope,
    /// or the dataset has no centroid slots — so ranking stays at exact
    /// baseline. This is the SINGLE fail-open boundary: any error inside
    /// [`Self::try_build_truth_context`] (a partial failure such as centroids
    /// loading fine but the graph batch call erroring) discards the
    /// already-computed `q_coords` and returns `(None, None, None)`, mirroring
    /// Python's one `try/except` around the whole computation.
    #[allow(clippy::too_many_arguments)]
    async fn build_truth_context(
        &self,
        use_truth_weight: bool,
        chunks_top_k: usize,
        query_vector: &[f32],
        dataset_id: Option<Uuid>,
        node_name: Option<&[String]>,
        node_name_filter_operator: &str,
        include_dlt_rows: bool,
    ) -> (
        Option<Vec<f64>>,
        Option<HashMap<String, NodeTruthState>>,
        Option<i64>,
    ) {
        if !use_truth_weight {
            return (None, None, None);
        }
        let Some(dataset_id) = dataset_id else {
            return (None, None, None);
        };

        match self
            .try_build_truth_context(
                chunks_top_k,
                query_vector,
                dataset_id,
                node_name,
                node_name_filter_operator,
                include_dlt_rows,
            )
            .await
        {
            Ok(Some((q_coords, truth_state_by_id, current_truth_epoch))) => (
                Some(q_coords),
                Some(truth_state_by_id),
                Some(current_truth_epoch),
            ),
            Ok(None) => (None, None, None),
            Err(error) => {
                debug!(%error, "truth-subspace lookup failed; using baseline ranking");
                (None, None, None)
            }
        }
    }

    /// Fallible inner body of [`Self::build_truth_context`]. The `Option` layer
    /// distinguishes "no centroids → no truth context" (`Ok(None)`) from a hard
    /// error (`Err`); both collapse to `(None, None, None)` at the caller. Every
    /// `.await?` propagates via `SearchError`'s `From<VectorDBError>` /
    /// `From<GraphDBError>` impls.
    async fn try_build_truth_context(
        &self,
        chunks_top_k: usize,
        query_vector: &[f32],
        dataset_id: Uuid,
        node_name: Option<&[String]>,
        node_name_filter_operator: &str,
        include_dlt_rows: bool,
    ) -> Result<Option<(Vec<f64>, HashMap<String, NodeTruthState>, i64)>, SearchError> {
        let centroids =
            load_centroids(self.vector_db.as_ref(), &dataset_id.to_string(), DEFAULT_K).await?;
        if centroids.is_empty() {
            return Ok(None);
        }

        let centroid_vectors: Vec<Vec<f64>> =
            centroids.iter().map(|c| c.centroid.clone()).collect();
        let query_vector_f64: Vec<f64> = query_vector.iter().map(|&v| v as f64).collect();
        let q_coords = pad_coords(
            &query_coords(&query_vector_f64, &centroid_vectors),
            DEFAULT_K,
        );
        // `centroids` is non-empty (checked above), so `max()` is always `Some`.
        #[allow(
            clippy::expect_used,
            reason = "centroids is non-empty (early-returned above), so max() cannot be None"
        )]
        let current_truth_epoch = centroids
            .iter()
            .map(|c| c.truth_epoch)
            .max()
            .expect("centroids is non-empty, checked above");

        let candidate_ids = self
            .candidate_chunk_ids(
                chunks_top_k,
                query_vector,
                node_name,
                node_name_filter_operator,
                include_dlt_rows,
            )
            .await?;
        if candidate_ids.is_empty() {
            return Ok(Some((q_coords, HashMap::new(), current_truth_epoch)));
        }

        let truth_state_by_id = self.graph_db.get_node_truth_state(&candidate_ids).await?;
        Ok(Some((q_coords, truth_state_by_id, current_truth_epoch)))
    }

    /// Candidate `DocumentChunk` ids whose truth alignments the truth lane
    /// batch-fetches (Python `_candidate_chunk_ids`, `hybrid_retriever.py:145-165`).
    ///
    /// Reuses the same [`search_collection`] entry point and candidate window
    /// (`chunks_top_k * 2`) as the chunk lane so the truth
    /// coords map covers exactly the chunks ranking can surface. `chunks_top_k`
    /// is the request-resolved value threaded down from `get_context`, not the
    /// constructor default, so a per-request `chunks_top_k`/`top_k` override
    /// widens or narrows the truth window in lockstep with the chunk lane
    /// (Python constructs the retriever per request, so its `self.chunks_top_k`
    /// is already request-resolved). Ids are derived via [`result_id`] and the
    /// `None`s dropped (Python's `if chunk_id:`).
    async fn candidate_chunk_ids(
        &self,
        chunks_top_k: usize,
        query_vector: &[f32],
        node_name: Option<&[String]>,
        node_name_filter_operator: &str,
        include_dlt_rows: bool,
    ) -> Result<Vec<String>, SearchError> {
        let candidate_limit = chunks_top_k.saturating_mul(2);
        if candidate_limit == 0 {
            return Ok(vec![]);
        }
        let hits = search_collections(
            &self.vector_db,
            chunk_collections(include_dlt_rows),
            include_dlt_rows.then_some((chunks::DLT_ROW_TYPE, "text")),
            query_vector,
            candidate_limit,
            node_name,
            node_name_filter_operator,
        )
        .await?;
        Ok(hits.iter().filter_map(result_id).collect())
    }

    /// Render the three lanes into the sectioned context the model is shown,
    /// spending the model's input window in the order the sections earn it.
    ///
    /// When the whole context fits the window it is rendered exactly as
    /// Python's `format_hybrid_context` renders it (`context.py:8-27`) — a
    /// hosted model with a 128k-token window pays nothing for this. When it
    /// does not fit, the budget decides: the graph sections first, because they
    /// say more per token than the prose they were built from, then whole raw
    /// passages best-ranked first for whatever is left. See [`budget`] for the
    /// measurements behind that order.
    /// The messages a completion over `completion_context` sends: the
    /// sectioned context, budgeted to the model's window (summarizing the
    /// passages that overflow it — part of assembling the context, so the
    /// `only_context` preview runs it too), in the prompt pair the budgeting
    /// selected. `None` when every section is empty. Shared by
    /// `get_completion` and the `only_context` preview.
    async fn build_completion_messages(
        &self,
        query: &str,
        completion_context: &SearchContext,
        session: &SessionContext,
        params: &SearchParams,
    ) -> Result<Option<Vec<Message>>, SearchError> {
        // Partition the flat context back into the three lanes by "kind".
        let mut chunks: Vec<SearchItem> = Vec::new();
        let mut entities: Vec<EntityResult> = Vec::new();
        let mut facts: Vec<FactResult> = Vec::new();
        for item in completion_context {
            match item.payload.get("kind").and_then(Value::as_str) {
                Some("entity") => entities.push(item_to_entity(item)),
                Some("fact") => facts.push(item_to_fact(item)),
                Some("chunk") => chunks.push(item.clone()),
                _ => {}
            }
        }
        // A caller may reuse context fetched under broader metadata settings.
        // Treat prompt construction as the final trust boundary and apply the
        // current request's projection to the cloned passages again.
        project_external_metadata(
            &mut chunks,
            params.include_external_metadata.unwrap_or(false),
            params.external_metadata_keys.as_deref().unwrap_or(&[]),
        );

        let configured_system_prompt = params
            .system_prompt
            .as_deref()
            .or(self.system_prompt.as_deref());
        let configured_system_prompt_path = params
            .system_prompt_path
            .as_deref()
            .or(self.system_prompt_path.as_deref());
        let configured_template = self.user_prompt_template.as_deref();
        let default_system_prompt =
            resolve_system_prompt(configured_system_prompt, configured_system_prompt_path)?;

        // Everything the prompt costs before a single retrieved item is added:
        // the system prompt, the template actually in use with the question
        // filled in, and the session history. Which wording is used is not
        // settled yet -- budgeting is what selects it -- so with nothing
        // configured both candidates are costed and the longer one wins, and
        // the budget is never optimistic.
        let overhead_system =
            if configured_system_prompt.is_none() && configured_system_prompt_path.is_none() {
                default_system_prompt
                    .len()
                    .max(HYBRID_SMALL_WINDOW_SYSTEM_PROMPT.len())
            } else {
                default_system_prompt.len()
            };
        let overhead_template = match configured_template {
            Some(template) => render_user_prompt(Some(template), query, "").len(),
            None => render_user_prompt(Some(DEFAULT_HYBRID_USER_PROMPT_TEMPLATE), query, "")
                .len()
                .max(
                    render_user_prompt(Some(HYBRID_SMALL_WINDOW_USER_PROMPT_TEMPLATE), query, "")
                        .len(),
                ),
        };
        let preferences = load_for_search(self.graph_db.as_ref(), params).await;
        let guidance = guidance_from(session, &preferences);
        let guidance_overhead = if guidance.is_empty() {
            0
        } else {
            2 + guidance.len()
        };
        let overhead = overhead_system
            + overhead_template
            + session.formatted_history.len()
            + guidance_overhead;

        // Python loads this while formatting the retrieved objects rather
        // than treating it as a candidate lane. Keep that boundary: the
        // optional prelude is context, but does not spend the hybrid
        // passages/entities/facts budget.
        let global_context = self.global_context_section(query, params).await?;

        let mut overflow_summaries =
            overflow::known(&chunks, self.budget.overflow_summary_file.as_deref());
        let (mut context_text, budgeted, unsummarized) =
            self.assemble_context(&chunks, &entities, &facts, overhead, &overflow_summaries);

        // A global prelude alone is context, matching Python's formatter.
        if context_text.is_empty() && global_context.is_empty() {
            return Ok(None);
        }

        // Passages that did not fit and have no summary yet: ask the answering
        // model for one, then rebuild the context with them in. Only the
        // passages this question actually pushed out are summarized. Summaries
        // from single-passage calls are cached, so `overflow::known()` above
        // already carries those from earlier questions; batched summaries
        // (`summarize_batch > 1`) are never cached and are paid again on every
        // question that pushes the same passages out.
        if budgeted && !unsummarized.is_empty() && self.budget.summarize_overflow {
            let to_summarize: Vec<(String, String)> = unsummarized
                .iter()
                .filter_map(|id| {
                    let chunk = chunks
                        .iter()
                        .find(|chunk| result_id(chunk).as_deref() == Some(id))?;
                    let text = payload_str_opt(&chunk.payload, "text")?;
                    Some((id.clone(), text))
                })
                .collect();
            if !to_summarize.is_empty() {
                let produced = overflow::summarize(
                    self.llm.as_ref(),
                    &to_summarize,
                    self.budget.summarize_batch.max(1),
                )
                .await;
                if !produced.is_empty() {
                    overflow_summaries.extend(produced);
                    let (rebuilt, _, _) = self.assemble_context(
                        &chunks,
                        &entities,
                        &facts,
                        overhead,
                        &overflow_summaries,
                    );
                    context_text = rebuilt;
                }
            }
        }
        let context_text = format_hybrid_context(
            (!global_context.is_empty()).then_some(global_context.as_str()),
            &context_text,
            "",
            "",
        );

        // A context that had to be budgeted is a context long enough to lose
        // the question in, and a model with a window that small is the one
        // that reads two brevity instructions as an instruction to say
        // nothing. That is the case the second pair of prompts exists for.
        let use_small_window = budgeted
            && configured_system_prompt.is_none()
            && configured_system_prompt_path.is_none();
        let system_prompt = if use_small_window {
            HYBRID_SMALL_WINDOW_SYSTEM_PROMPT.to_string()
        } else {
            default_system_prompt
        };
        let template = configured_template.unwrap_or(if budgeted {
            HYBRID_SMALL_WINDOW_USER_PROMPT_TEMPLATE
        } else {
            DEFAULT_HYBRID_USER_PROMPT_TEMPLATE
        });

        let user_prompt = render_user_prompt(Some(template), query, &context_text);

        debug!(
            context_items = completion_context.len(),
            "Hybrid context assembled:\n{context_text}"
        );
        debug!("LLM user prompt:\n{user_prompt}");

        Ok(Some(build_messages_with_history(
            system_prompt,
            user_prompt,
            session,
            &guidance,
        )))
    }

    /// Build Python's `## Global context` hybrid section. Dataset filtering
    /// is applied to both the root and vector-summary reads by the shared
    /// loader; a missing vector collection is an empty channel.
    async fn global_context_section(
        &self,
        query: &str,
        params: &SearchParams,
    ) -> Result<String, SearchError> {
        if !params
            .include_global_context_index
            .unwrap_or(self.include_global_context_index)
            || query.is_empty()
        {
            return Ok(String::new());
        }
        let prelude = crate::utils::build_global_context_prelude(
            query,
            params
                .global_context_index_top_k
                .unwrap_or(self.global_context_index_top_k),
            params
                .dataset_ids
                .as_deref()
                .filter(|dataset_ids| !dataset_ids.is_empty()),
            self.graph_db.as_ref(),
            self.vector_db.as_ref(),
            self.embedding_engine.as_ref(),
        )
        .await?;
        Ok(if prelude.is_empty() {
            String::new()
        } else {
            format!("## Global context\n{prelude}")
        })
    }

    fn assemble_context(
        &self,
        chunks: &[SearchItem],
        entities: &[EntityResult],
        facts: &[FactResult],
        overhead_chars: usize,
        overflow_summaries: &HashMap<String, String>,
    ) -> (String, bool, Vec<String>) {
        let unbudgeted = format_hybrid_context(
            None,
            &format_passages(chunks),
            &format_entities(entities),
            &format_facts(facts),
        );

        let budget = context_budget_chars(
            self.llm.max_context_length(),
            self.completion_reserve_tokens(),
            overhead_chars,
            self.budget.max_context_tokens,
        );
        if unbudgeted.len() <= budget {
            return (unbudgeted, false, Vec::new());
        }

        let graph_budget = graph_budget_chars(budget);
        let entities_section = take_blocks_within(
            ENTITIES_SECTION_HEADER,
            entities.iter().map(format_entity),
            "\n\n",
            graph_budget,
        );
        let facts_section = take_blocks_within(
            FACTS_SECTION_HEADER,
            fact_bullets(facts),
            "\n",
            graph_budget.saturating_sub(section_cost(&entities_section, SECTION_SEPARATOR)),
        );

        let graph_spend = section_cost(&entities_section, SECTION_SEPARATOR)
            + section_cost(&facts_section, SECTION_SEPARATOR);
        let (passages, unsummarized) = format_passages_within_budget(
            chunks,
            budget.saturating_sub(graph_spend),
            overflow_summaries,
        );

        let entities_section = entities_section.unwrap_or_default();
        let facts_section = facts_section.unwrap_or_default();
        let context = format_hybrid_context(None, &passages, &entities_section, &facts_section);
        debug!(
            was = unbudgeted.len(),
            now = context.len(),
            budget,
            "Hybrid context budgeted to the model's input window"
        );
        (context, true, unsummarized)
    }

    /// Tokens held back from the window for the answer itself.
    ///
    /// **This number and the adapter's own output cap are one decision, and
    /// they must agree.** The reserve is how much of the window the prompt
    /// leaves unspent; the output cap is how much of it the decoder is allowed
    /// to use. Reserve less than the decoder may write and a long answer runs
    /// off the end of the window mid-generation, which is not a truncated
    /// answer but a hard rejection. An on-device adapter's output-token cap
    /// is the other half of this pair; change one and change the other.
    ///
    /// 512 tokens is roughly 380 words — ample for a RAG answer — and on a
    /// 4096-token window buying it back from a quarter-window reserve is worth
    /// about one more whole passage of context.
    fn completion_reserve_tokens(&self) -> u32 {
        COMPLETION_RESERVE_TOKENS
    }
}

/// What [`format_hybrid_context`] costs to put one more section in: the
/// `"\n\n"` it joins them with.
const SECTION_SEPARATOR: usize = 2;

/// Window tokens kept for the answer. Paired with the LLM adapter's own
/// output cap — see [`HybridRetriever::completion_reserve_tokens`].
const COMPLETION_RESERVE_TOKENS: u32 = 512;

/// Tag a chunk lane [`SearchItem`] with `"kind": "chunk"` and carry its paired
/// summary onto the item's own payload — Python's `chunk_summaries` map, which
/// it keeps on the retrieved objects but no longer renders into the prompt.
fn tag_chunk_item(mut item: SearchItem, chunk_summaries: &HashMap<String, String>) -> SearchItem {
    let summary = result_id(&item).and_then(|id| chunk_summaries.get(&id).cloned());
    if let Value::Object(map) = &mut item.payload {
        map.insert("kind".to_string(), Value::String("chunk".to_string()));
        if let Some(summary) = summary {
            map.insert("chunk_summary".to_string(), Value::String(summary));
        }
    }
    item
}

/// Stamp an entity's or fact's own dataset membership onto its item, like a
/// chunk's: the datasets the result came from. (It once fed a post-search
/// dataset filter; per-dataset storage replaced that.)
///
/// `membership` is what the item's own vector row records (`Entity_name` for
/// an entity, `EdgeType` for a fact; see
/// [`dataset_membership`](results::dataset_membership)). It used to be the
/// request's whole scope instead, which admitted every entity and fact under
/// any scope, so a scoped search could answer from datasets outside it — with
/// access control, datasets the caller may not read. An item whose row carries
/// no membership gets no key and is dropped under a scope (fail closed).
fn stamp_membership(mut item: SearchItem, membership: &[String]) -> SearchItem {
    if membership.is_empty() {
        return item;
    }
    if let Value::Object(map) = &mut item.payload {
        map.insert(
            "dataset_ids".to_string(),
            Value::Array(membership.iter().cloned().map(Value::String).collect()),
        );
    }
    item
}

/// Convert an [`EntityResult`] into a `"kind": "entity"` tagged [`SearchItem`],
/// nesting the edge bullets as a JSON array so downstream consumers can walk
/// them without a second schema, stamped with the entity's own dataset
/// membership (see [`stamp_membership`]).
fn entity_to_item(entity: &EntityResult) -> SearchItem {
    let edges: Vec<Value> = entity
        .edges
        .iter()
        .map(|edge| {
            json!({
                "text": edge.text,
                "source": edge.source,
                "target": edge.target,
                "source_id": edge.source_id,
                "relationship": edge.relationship,
                "target_id": edge.target_id,
                "edge_type_id": edge.edge_type_id,
                "edge_object_id": edge.edge_object_id,
            })
        })
        .collect();

    stamp_membership(
        SearchItem {
            id: Uuid::parse_str(&entity.id).ok(),
            score: None,
            payload: json!({
                "kind": "entity",
                "id": entity.id,
                "name": entity.name,
                "description": entity.description,
                "type": entity.entity_type,
                "edges": edges,
            }),
        },
        &entity.dataset_ids,
    )
}

/// Convert a [`FactResult`] into a `"kind": "fact"` tagged [`SearchItem`]. No
/// `source_id`/`target_id`/`edges` — the field-level contract that lets a
/// kind-aware id extractor skip facts. Stamped with the fact's own dataset
/// membership (see [`stamp_membership`]).
fn fact_to_item(fact: &FactResult) -> SearchItem {
    stamp_membership(
        SearchItem {
            id: Uuid::parse_str(&fact.id).ok(),
            score: None,
            payload: json!({
                "kind": "fact",
                "id": fact.id,
                "text": fact.text,
            }),
        },
        &fact.dataset_ids,
    )
}

fn payload_str(value: &Value, key: &str) -> String {
    value
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

fn payload_str_opt(value: &Value, key: &str) -> Option<String> {
    value.get(key).and_then(Value::as_str).map(str::to_string)
}

/// Reconstruct an [`EntityResult`] from a `"kind": "entity"` tagged item.
fn item_to_entity(item: &SearchItem) -> EntityResult {
    let payload = &item.payload;
    let edges = payload
        .get("edges")
        .and_then(Value::as_array)
        .map(|edges| {
            edges
                .iter()
                .map(|edge| EdgeBullet {
                    text: payload_str(edge, "text"),
                    source: payload_str_opt(edge, "source"),
                    target: payload_str_opt(edge, "target"),
                    source_id: payload_str_opt(edge, "source_id"),
                    relationship: payload_str_opt(edge, "relationship"),
                    target_id: payload_str_opt(edge, "target_id"),
                    edge_type_id: payload_str_opt(edge, "edge_type_id"),
                    edge_object_id: payload_str_opt(edge, "edge_object_id"),
                })
                .collect()
        })
        .unwrap_or_default();

    EntityResult {
        id: payload_str(payload, "id"),
        name: payload_str(payload, "name"),
        description: payload_str_opt(payload, "description"),
        entity_type: payload_str_opt(payload, "type"),
        edges,
        // Only fact selection reads it, and that runs before serialization.
        covered_edge_type_ids: vec![],
        dataset_ids: payload_str_array(payload, "dataset_ids"),
    }
}

/// Reconstruct a [`FactResult`] from a `"kind": "fact"` tagged item.
fn item_to_fact(item: &SearchItem) -> FactResult {
    FactResult {
        id: payload_str(&item.payload, "id"),
        text: payload_str(&item.payload, "text"),
        dataset_ids: payload_str_array(&item.payload, "dataset_ids"),
    }
}

fn payload_str_array(value: &Value, key: &str) -> Vec<String> {
    value
        .get(key)
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

#[async_trait]
impl SearchRetriever for HybridRetriever {
    fn search_type(&self) -> SearchType {
        SearchType::HybridCompletion
    }

    fn dataset_scoping(&self) -> super::DatasetScoping {
        super::DatasetScoping::Membership
    }

    fn previews_empty_context(&self, params: &SearchParams) -> bool {
        params
            .include_global_context_index
            .unwrap_or(self.include_global_context_index)
    }

    #[cfg(test)]
    fn applied_tuning(&self) -> crate::retrievers::AppliedTuning {
        crate::retrievers::AppliedTuning {
            hybrid: Some(self.budget.clone()),
            ..Default::default()
        }
    }

    fn merge_session_contexts(
        &self,
        raw: Option<SearchContext>,
        conversational: Option<SearchContext>,
        params: &SearchParams,
    ) -> SearchContext {
        self.resolve_lanes(params).merge_lanes(raw, conversational)
    }

    /// Python `HybridRetriever.append_references` (`hybrid_retriever.py:373`
    /// → `cite_hybrid_completions`, `hybrid/references.py`): when
    /// `include_references` is on and the answer is plain text (no
    /// `response_schema`, Python's `response_model is str`), each string
    /// answer gets an answer-grounded Evidence block cited from the **chunk
    /// lane only** — the passages the LLM actually read. Entity and fact
    /// items are never cited.
    ///
    /// Python's list branch (one context per answer) only arises for a
    /// `query_batch`, which HYBRID_COMPLETION rejects here (Python dev
    /// accepts it; see `get_context_batch`), so the single context covers
    /// every answer — each still grounded by its own text
    /// (`append_chunk_evidence`). Structured hybrid evidence
    /// (`context_evidence`) is not ported: Python dev has none yet.
    fn append_references(
        &self,
        output: SearchOutput,
        context: &SearchContext,
        params: &SearchParams,
    ) -> SearchOutput {
        if !params.include_references || params.response_schema.is_some() {
            return output;
        }
        let chunks: Vec<SearchItem> = context
            .iter()
            .filter(|item| item.payload.get("kind").and_then(Value::as_str) == Some("chunk"))
            .cloned()
            .collect();
        crate::utils::references::append_chunk_evidence(output, &chunks)
    }

    async fn get_context(
        &self,
        query: &str,
        params: &SearchParams,
    ) -> Result<SearchContext, SearchError> {
        let lanes = self.resolve_lanes(params);
        // Python raises `NoDataError` here (`hybrid_retriever.py:102-109`,
        // SDK-270): an empty graph is a state problem, not a query miss, and
        // this is the default search type — it must not answer a fresh install
        // with an empty context while the other completion types report it.
        if self.graph_db.is_empty().await? {
            return Err(SearchError::NotFound(EMPTY_GRAPH_MESSAGE.to_string()));
        }

        // Python's `_retrieve_one`: fetch uncut, then cut to the lane limits
        // straight away. The lanes already return at most their limits, so the
        // cut only decides the facts (against the entities shown).
        let preferences = load_for_search(self.graph_db.as_ref(), params).await;
        let personal_influence = params
            .personalization
            .as_ref()
            .map_or(0.0, |config| config.influence);
        let candidates = self
            .fetch_candidates(
                query,
                &lanes,
                params.dataset_id,
                &preferences,
                personal_influence,
            )
            .await?;
        Ok(candidates
            .finalize(lanes.chunks_top_k, lanes.entities_top_k, None)
            .into_context())
    }

    async fn completion_messages(
        &self,
        query: &str,
        context: &SearchContext,
        session: &SessionContext,
        params: &SearchParams,
    ) -> Result<Option<Vec<Message>>, SearchError> {
        self.build_completion_messages(query, context, session, params)
            .await
    }

    async fn get_completion(
        &self,
        query: &str,
        context: Option<SearchContext>,
        session: &SessionContext,
        params: &SearchParams,
    ) -> Result<SearchOutput, SearchError> {
        let completion_context = match context {
            Some(existing_context) => existing_context,
            None => self.get_context(query, params).await?,
        };

        // Python's `skip_completion_on_empty_context` (`hybrid_retriever.py:52,
        // 246-253`, SDK-270): search is not an LLM gateway, and with every
        // section empty the only possible answer is a "no context provided"
        // deflection. No completion, no session turn — `Texts([])` is not the
        // `Text` the orchestrator records a QA turn for.
        let Some(messages) = self
            .build_completion_messages(query, &completion_context, session, params)
            .await?
        else {
            return Ok(skip_completion_on_empty_context());
        };

        crate::retrievers::graph_core::complete(
            self.llm.as_ref(),
            messages,
            params,
            self.generation_options.clone(),
        )
        .await
    }

    /// HYBRID_COMPLETION rejects query batches at every entry point. No
    /// default per-query-loop fallback. This is a deviation: Python's
    /// `_reject_query_batch` is gone, and Python dev's `HybridRetriever`
    /// answers a `query_batch` by retrieving each query concurrently
    /// (`get_retrieved_objects`, `hybrid_retriever.py:134`). TEMPORAL still
    /// rejects batches in both.
    async fn get_context_batch(
        &self,
        _queries: &[String],
        _params: &SearchParams,
    ) -> Result<Vec<SearchContext>, SearchError> {
        Err(SearchError::InvalidInput(
            "HYBRID_COMPLETION does not support query_batch.".to_string(),
        ))
    }

    async fn get_completion_batch(
        &self,
        _queries: &[String],
        _contexts: Option<Vec<SearchContext>>,
        _session: &SessionContext,
        _params: &SearchParams,
    ) -> Result<Vec<SearchOutput>, SearchError> {
        Err(SearchError::InvalidInput(
            "HYBRID_COMPLETION does not support query_batch.".to_string(),
        ))
    }

    async fn unavailable_reason(&self) -> Option<String> {
        // Like Python: skip the check on an empty graph, run hybrid if a backend errors.
        if self.graph_db.is_empty().await.unwrap_or(true) {
            return None;
        }
        let chunks = chunks::has_chunk_collection(self.vector_db.as_ref()).await;
        let dlt = chunks::has_dlt_rows(self.vector_db.as_ref()).await;
        match (chunks, dlt) {
            (Ok(false), Ok(false)) => {
                Some("DocumentChunk_text and DltRow_text collections missing".to_string())
            }
            (Ok(true), _) | (_, Ok(true)) => None,
            (Err(error), _) => {
                debug!(%error, "hybrid chunk collection check failed; running hybrid");
                None
            }
            (_, Err(error)) => {
                debug!(%error, "hybrid DLT collection check failed; running hybrid");
                None
            }
        }
    }
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code — panics are acceptable failures"
)]
mod retriever_tests {
    use std::borrow::Cow;
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    use async_trait::async_trait;
    use cognee_embedding::EmbeddingResult;
    use cognee_embedding::engine::EmbeddingEngine;
    use cognee_graph::{GraphDBTrait, MockGraphDB};
    use cognee_llm::{GenerationOptions, GenerationResponse, Llm, LlmResult, Message, TokenUsage};
    use cognee_models::{EdgeType, GlobalContextSummary};
    use cognee_vector::{MockVectorDB, VectorDB, VectorPoint};
    use serde_json::{Value, json};
    use uuid::Uuid;

    use cognee_session::SessionContext;

    use super::HybridRetriever;
    use super::entities::ENTITIES_SECTION_HEADER;
    use super::facts::FACTS_SECTION_HEADER;
    use crate::retrievers::SearchRetriever;
    use crate::types::{SearchContext, SearchError, SearchItem, SearchOutput, SearchParams};
    use crate::utils::DEFAULT_RAG_SYSTEM_PROMPT;

    const CHUNK_TEXT: &str = "the rust ownership model chunk";
    const ENTITY_NAME: &str = "Alice";
    const BULLET_TEXT: &str = "Alice works at Acme.";
    const FACT_TEXT: &str = "Acme acquired Initech.";

    #[test]
    fn dlt_contract_enables_all_structured_entity_collections() {
        assert_eq!(super::entity_collections(false), &[("Entity", "name")]);
        assert_eq!(
            super::entity_collections(true),
            &[
                ("Entity", "name"),
                ("DltColumn", "properties"),
                ("SchemaTable", "name"),
                ("SchemaRelationship", "name"),
            ]
        );
    }

    struct AlignedEmbedding;

    #[async_trait]
    impl EmbeddingEngine for AlignedEmbedding {
        async fn embed(&self, texts: &[&str]) -> EmbeddingResult<Vec<Vec<f32>>> {
            Ok(texts.iter().map(|_| vec![1.0, 0.0]).collect())
        }
        fn dimension(&self) -> usize {
            2
        }
        fn batch_size(&self) -> usize {
            8
        }
        fn max_sequence_length(&self) -> usize {
            128
        }
    }

    #[derive(Default)]
    struct CapturingLlm {
        last_messages: Mutex<Vec<Message>>,
        response_text: String,
        structured_response: Option<Value>,
        /// Reported window; `None` keeps the trait default.
        max_context: Option<u32>,
    }

    #[async_trait]
    impl Llm for CapturingLlm {
        async fn generate(
            &self,
            messages: Vec<Message>,
            _options: Option<GenerationOptions>,
        ) -> LlmResult<GenerationResponse> {
            self.last_messages.lock().unwrap().clone_from(&messages);
            Ok(GenerationResponse {
                content: self.response_text.clone(),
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
            messages: Vec<Message>,
            _json_schema: &Value,
            _options: Option<GenerationOptions>,
        ) -> LlmResult<Value> {
            self.last_messages.lock().unwrap().clone_from(&messages);
            Ok(self
                .structured_response
                .clone()
                .unwrap_or_else(|| json!({ "ok": true })))
        }

        fn model(&self) -> &str {
            "test-model"
        }

        fn max_context_length(&self) -> u32 {
            self.max_context.unwrap_or(4096)
        }
    }

    async fn edge_props(edge_text: &str) -> HashMap<Cow<'static, str>, Value> {
        let mut props: HashMap<Cow<'static, str>, Value> = HashMap::new();
        props.insert(Cow::from("edge_text"), json!(edge_text));
        props
    }

    /// Build vector + graph DBs holding one chunk, one entity (Alice with a
    /// works_at edge to Acme), and two EdgeType rows (one that becomes an entity
    /// bullet, one that survives as a standalone fact).
    async fn populated_dbs() -> (Arc<dyn VectorDB>, Arc<dyn GraphDBTrait>, Uuid) {
        let db = MockVectorDB::new();

        // DocumentChunk_text lane.
        db.create_collection("DocumentChunk", "text", 2)
            .await
            .unwrap();
        let chunk_id = Uuid::new_v4();
        db.index_points(
            "DocumentChunk",
            "text",
            &[VectorPoint::new(chunk_id, vec![1.0, 0.0])
                .with_metadata("id", json!(chunk_id.to_string()))
                .with_metadata("text", json!(CHUNK_TEXT))
                .with_metadata(
                    "external_metadata",
                    json!(r#"{"created_at":"2024-01-15","source_id":"private"}"#),
                )],
        )
        .await
        .unwrap();

        // Entity_name lane.
        db.create_collection("Entity", "name", 2).await.unwrap();
        let alice_id = Uuid::new_v4();
        db.index_points(
            "Entity",
            "name",
            &[VectorPoint::new(alice_id, vec![1.0, 0.0])
                .with_metadata("id", json!(alice_id.to_string()))
                .with_metadata("name", json!(ENTITY_NAME))],
        )
        .await
        .unwrap();

        // EdgeType_relationship_name lane: two rows.
        db.create_collection("EdgeType", "relationship_name", 2)
            .await
            .unwrap();
        let bullet_edge_id = EdgeType::deterministic_id(BULLET_TEXT);
        let fact_edge_id = EdgeType::deterministic_id(FACT_TEXT);
        db.index_points(
            "EdgeType",
            "relationship_name",
            &[
                VectorPoint::new(bullet_edge_id, vec![1.0, 0.0])
                    .with_metadata("id", json!(bullet_edge_id.to_string()))
                    .with_metadata("text", json!(BULLET_TEXT)),
                VectorPoint::new(fact_edge_id, vec![1.0, 0.0])
                    .with_metadata("id", json!(fact_edge_id.to_string()))
                    .with_metadata("text", json!(FACT_TEXT)),
            ],
        )
        .await
        .unwrap();

        // Graph: Alice --works_at--> Acme, with the bullet edge_text.
        let graph = MockGraphDB::new();
        graph
            .add_node_raw(json!({ "id": alice_id.to_string(), "name": ENTITY_NAME }))
            .await
            .unwrap();
        graph
            .add_node_raw(json!({ "id": "acme-id", "name": "Acme" }))
            .await
            .unwrap();
        graph
            .add_edge(
                &alice_id.to_string(),
                "acme-id",
                "works_at",
                Some(edge_props(BULLET_TEXT).await),
            )
            .await
            .unwrap();

        (Arc::new(db), Arc::new(graph), alice_id)
    }

    #[allow(clippy::too_many_arguments)]
    fn retriever(
        vector_db: Arc<dyn VectorDB>,
        graph_db: Arc<dyn GraphDBTrait>,
        llm: Arc<dyn Llm>,
    ) -> HybridRetriever {
        HybridRetriever::new(
            vector_db,
            Arc::new(AlignedEmbedding),
            graph_db,
            llm,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
    }

    async fn global_context_dbs(
        dataset_id: Uuid,
        other_dataset_id: Uuid,
    ) -> (Arc<dyn VectorDB>, Arc<dyn GraphDBTrait>) {
        let vector = MockVectorDB::new();
        vector
            .create_collection(GlobalContextSummary::TYPE, "text", 2)
            .await
            .unwrap();
        vector
            .index_points(
                GlobalContextSummary::TYPE,
                "text",
                &[
                    VectorPoint::new(Uuid::new_v4(), vec![1.0, 0.0])
                        .with_metadata("text", json!("their nearest area"))
                        .with_metadata("dataset_id", json!(other_dataset_id.to_string())),
                    VectorPoint::new(Uuid::new_v4(), vec![0.9, 0.1])
                        .with_metadata("text", json!("our first area"))
                        .with_metadata("dataset_id", json!(dataset_id.to_string())),
                    VectorPoint::new(Uuid::new_v4(), vec![0.8, 0.2])
                        .with_metadata("text", json!("our second area"))
                        .with_metadata("dataset_id", json!(dataset_id.to_string())),
                ],
            )
            .await
            .unwrap();

        let graph = MockGraphDB::new();
        for (scope, text) in [(other_dataset_id, "their world"), (dataset_id, "our world")] {
            let root =
                GlobalContextSummary::new(Uuid::new_v4(), text, scope.to_string(), 1, true, None);
            graph
                .add_node_raw(serde_json::to_value(root).unwrap())
                .await
                .unwrap();
        }
        (Arc::new(vector), Arc::new(graph))
    }

    #[tokio::test]
    async fn global_context_is_default_off_and_request_can_enable_and_size_it() {
        let mine = Uuid::new_v4();
        let (vector, graph) = global_context_dbs(mine, Uuid::new_v4()).await;
        let retriever = retriever(vector, graph, Arc::new(CapturingLlm::default()));
        let context = SearchContext::new();
        assert!(
            retriever
                .completion_messages(
                    "question",
                    &context,
                    &SessionContext::default(),
                    &SearchParams::default(),
                )
                .await
                .unwrap()
                .is_none()
        );

        let params = SearchParams {
            include_global_context_index: Some(true),
            global_context_index_top_k: Some(2),
            dataset_id: Some(mine),
            dataset_ids: Some(vec![mine]),
            ..Default::default()
        };
        let messages = retriever
            .completion_messages("question", &context, &SessionContext::default(), &params)
            .await
            .unwrap()
            .expect("global context alone is completion context");
        let user = &messages.last().unwrap().content;
        assert!(user.contains("## Global context\nWorld summary:\nour world"));
        assert!(user.contains("Relevant areas:\nour first area\n\nour second area"));
        assert!(!user.contains("their world"));
        assert!(!user.contains("their nearest area"));
    }

    #[tokio::test]
    async fn constructor_global_context_knobs_are_overridden_per_request() {
        let mine = Uuid::new_v4();
        let (vector, graph) = global_context_dbs(mine, Uuid::new_v4()).await;
        let mut retriever = retriever(vector, graph, Arc::new(CapturingLlm::default()));
        retriever.include_global_context_index = true;
        retriever.global_context_index_top_k = 1;
        let scope = SearchParams {
            dataset_ids: Some(vec![mine]),
            ..Default::default()
        };
        let messages = retriever
            .completion_messages(
                "question",
                &SearchContext::new(),
                &SessionContext::default(),
                &scope,
            )
            .await
            .unwrap()
            .unwrap();
        assert!(messages[1].content.contains("our first area"));
        assert!(!messages[1].content.contains("our second area"));

        let disabled = SearchParams {
            include_global_context_index: Some(false),
            ..scope
        };
        assert!(
            retriever
                .completion_messages(
                    "question",
                    &SearchContext::new(),
                    &SessionContext::default(),
                    &disabled,
                )
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn missing_summary_index_fails_open_to_root_without_spending_lane_budget() {
        let mine = Uuid::new_v4();
        let graph = MockGraphDB::new();
        let root = GlobalContextSummary::new(
            Uuid::new_v4(),
            "x".repeat(10_000),
            mine.to_string(),
            1,
            true,
            None,
        );
        graph
            .add_node_raw(serde_json::to_value(root).unwrap())
            .await
            .unwrap();
        let mut retriever = retriever(
            Arc::new(MockVectorDB::new()),
            Arc::new(graph),
            Arc::new(CapturingLlm {
                max_context: Some(1_024),
                ..Default::default()
            }),
        );
        retriever.budget.max_context_tokens = Some(1_024);
        let context = vec![SearchItem {
            id: Some(Uuid::new_v4()),
            score: Some(1.0),
            payload: json!({"kind": "chunk", "text": "kept passage"}),
        }];
        let params = SearchParams {
            include_global_context_index: Some(true),
            dataset_ids: Some(vec![mine]),
            ..Default::default()
        };
        let messages = retriever
            .completion_messages("question", &context, &SessionContext::default(), &params)
            .await
            .unwrap()
            .unwrap();
        let user = &messages[1].content;
        assert!(user.contains("## Global context\nWorld summary:"));
        assert!(user.contains("## Relevant passages\nkept passage"));
        assert!(
            user.find("## Global context").unwrap() < user.find("## Relevant passages").unwrap()
        );
    }

    /// The session merge sizes each kind from the request's lane knobs, then
    /// `top_k`, then the retriever's defaults (the same resolution a turn's
    /// retrieval uses).
    #[tokio::test]
    async fn session_merge_caps_each_kind_from_the_resolved_lanes() {
        let (vector_db, graph_db, _alice) = populated_dbs().await;
        let retriever = retriever(vector_db, graph_db, Arc::new(CapturingLlm::default()));
        let lane = |prefix: &str| -> SearchContext {
            ["chunk", "entity", "fact"]
                .iter()
                .flat_map(|kind| {
                    (0..4).map(move |n| SearchItem {
                        id: None,
                        score: None,
                        payload: json!({ "kind": kind, "id": format!("{prefix}-{kind}-{n}") }),
                    })
                })
                .collect()
        };
        let count = |context: &SearchContext, wanted: &str| {
            kinds(context).iter().filter(|k| *k == wanted).count()
        };

        let params = SearchParams {
            top_k: Some(2),
            facts_top_k: Some(3),
            ..Default::default()
        };
        let merged = retriever.merge_session_contexts(Some(lane("r")), Some(lane("c")), &params);
        assert_eq!(count(&merged, "chunk"), 2);
        assert_eq!(count(&merged, "entity"), 2);
        assert_eq!(count(&merged, "fact"), 3);

        // Without a request knob the retriever's own defaults apply.
        let merged = retriever.merge_session_contexts(
            Some(lane("r")),
            Some(lane("c")),
            &SearchParams::default(),
        );
        assert_eq!(count(&merged, "chunk"), super::DEFAULT_TOP_K);
    }

    fn kinds(context: &SearchContext) -> Vec<String> {
        context
            .iter()
            .filter_map(|item| {
                item.payload
                    .get("kind")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
            .collect()
    }

    /// The `text` bodies of the chunk items, in context order.
    fn chunk_texts(context: &SearchContext) -> Vec<String> {
        context
            .iter()
            .filter(|item| item.payload.get("kind").and_then(Value::as_str) == Some("chunk"))
            .filter_map(|item| {
                item.payload
                    .get("text")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
            .collect()
    }

    #[tokio::test]
    async fn get_context_returns_tagged_chunk_entity_and_fact_items() {
        let (vector_db, graph_db, _alice) = populated_dbs().await;
        let llm = Arc::new(CapturingLlm::default());
        let retriever = retriever(vector_db, graph_db, llm);

        let context = retriever
            .get_context("query", &SearchParams::default())
            .await
            .unwrap();

        assert_eq!(kinds(&context), vec!["chunk", "entity", "fact"]);

        let chunk = &context[0];
        assert_eq!(chunk.payload["text"], json!(CHUNK_TEXT));
        assert!(chunk.payload.get("external_metadata").is_none());

        let entity = &context[1];
        assert_eq!(entity.payload["name"], json!(ENTITY_NAME));
        assert!(entity.payload["edges"].is_array());

        let fact = &context[2];
        assert_eq!(fact.payload["text"], json!(FACT_TEXT));
    }

    #[tokio::test]
    async fn external_metadata_projection_reaches_only_context_and_completion_context() {
        let (vector_db, graph_db, _alice) = populated_dbs().await;
        let llm = Arc::new(CapturingLlm::default());
        let retriever = retriever(vector_db, graph_db, Arc::clone(&llm) as Arc<dyn Llm>);
        let params = SearchParams {
            include_external_metadata: Some(true),
            external_metadata_keys: Some(vec!["created_at".into(), "missing".into()]),
            ..Default::default()
        };

        let context = retriever.get_context("query", &params).await.unwrap();
        let chunk = context
            .iter()
            .find(|item| item.payload.get("kind").and_then(Value::as_str) == Some("chunk"))
            .unwrap();
        assert_eq!(
            chunk.payload["external_metadata"],
            json!({"created_at": "2024-01-15"})
        );
        assert!(!chunk.payload.to_string().contains("source_id"));

        retriever
            .get_completion(
                "query",
                Some(context.clone()),
                &SessionContext::default(),
                &params,
            )
            .await
            .unwrap();
        let user = {
            let messages = llm.last_messages.lock().unwrap();
            messages[1].content.clone()
        };
        assert!(user.contains("created_at: 2024-01-15\n"));
        assert!(!user.contains("source_id"));
        assert!(!user.contains("private"));

        retriever
            .get_completion(
                "query",
                Some(context),
                &SessionContext::default(),
                &SearchParams::default(),
            )
            .await
            .unwrap();
        let messages = llm.last_messages.lock().unwrap();
        assert!(!messages[1].content.contains("created_at"));
    }

    /// Entity and fact items carry their **own** dataset membership, read
    /// from their vector rows — not the request's scope. They used to be
    /// stamped with the whole scope, which admitted every entity and fact under
    /// any scope: with access control, a search scoped to the caller's
    /// readable datasets answered from datasets outside it.
    ///
    /// Setup: the entity's `Entity_name` row belongs to dataset A, the fact's
    /// `EdgeType` row to dataset B. Expected: each item is stamped with its own
    /// dataset whatever the scope, so a scope of {A} keeps the entity and drops
    /// the fact, {A, B} keeps both, and an unrelated scope keeps neither.
    #[tokio::test]
    async fn entity_and_fact_items_carry_their_own_dataset_membership() {
        let (vector_db, graph_db, alice) = populated_dbs().await;
        let dataset_a = Uuid::new_v4();
        let dataset_b = Uuid::new_v4();
        vector_db
            .index_points(
                "Entity",
                "name",
                &[VectorPoint::new(alice, vec![1.0, 0.0])
                    .with_metadata("id", json!(alice.to_string()))
                    .with_metadata("name", json!(ENTITY_NAME))
                    .with_metadata("dataset_id", json!(dataset_a.to_string()))],
            )
            .await
            .unwrap();
        let fact_edge_id = EdgeType::deterministic_id(FACT_TEXT);
        vector_db
            .index_points(
                "EdgeType",
                "relationship_name",
                &[VectorPoint::new(fact_edge_id, vec![1.0, 0.0])
                    .with_metadata("id", json!(fact_edge_id.to_string()))
                    .with_metadata("text", json!(FACT_TEXT))
                    .with_metadata("dataset_id", json!(dataset_b.to_string()))],
            )
            .await
            .unwrap();
        let llm = Arc::new(CapturingLlm::default());
        let retriever = retriever(vector_db, graph_db, llm);

        let unrelated = Uuid::new_v4();
        let params = SearchParams {
            dataset_ids: Some(vec![unrelated]),
            ..SearchParams::default()
        };
        let context = retriever.get_context("query", &params).await.unwrap();
        for item in &context {
            match item.payload.get("kind").and_then(Value::as_str) {
                Some("entity") => {
                    assert_eq!(item.payload["dataset_ids"], json!([dataset_a.to_string()]))
                }
                Some("fact") => {
                    assert_eq!(item.payload["dataset_ids"], json!([dataset_b.to_string()]))
                }
                _ => {}
            }
        }
    }

    #[tokio::test]
    async fn facts_are_gated_off_when_node_name_is_set() {
        let (vector_db, graph_db, _alice) = populated_dbs().await;
        let llm = Arc::new(CapturingLlm::default());
        let retriever = retriever(vector_db, graph_db, llm);

        let params = SearchParams {
            node_name: Some(vec!["some-set".to_string()]),
            ..SearchParams::default()
        };
        let context = retriever.get_context("query", &params).await.unwrap();

        // No item is tagged as a fact when the search is node-scoped.
        assert!(!kinds(&context).iter().any(|kind| kind == "fact"));
    }

    #[tokio::test]
    async fn get_completion_renders_all_section_headers() {
        let (vector_db, graph_db, _alice) = populated_dbs().await;
        let llm = Arc::new(CapturingLlm {
            response_text: "hybrid answer".to_string(),
            ..Default::default()
        });
        let retriever = retriever(vector_db, graph_db, Arc::clone(&llm) as Arc<dyn Llm>);

        let output = retriever
            .get_completion(
                "what happened?",
                None,
                &SessionContext::default(),
                &SearchParams::default(),
            )
            .await
            .unwrap();

        match output {
            SearchOutput::Text(text) => assert_eq!(text, "hybrid answer"),
            _ => panic!("expected text output"),
        }

        let messages = llm.last_messages.lock().unwrap().clone();
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].content, DEFAULT_RAG_SYSTEM_PROMPT);
        let user = &messages[1].content;
        assert!(user.contains("what happened?"));
        assert!(user.contains("## Relevant passages"));
        assert!(user.contains(ENTITIES_SECTION_HEADER));
        assert!(user.contains(FACTS_SECTION_HEADER));
        assert!(user.contains(CHUNK_TEXT));
        assert!(user.contains(FACT_TEXT));
    }

    /// `only_context` on HYBRID_COMPLETION returns exactly the messages the
    /// completion sends, without calling the LLM.
    #[tokio::test]
    async fn completion_messages_match_the_completion_prompt() {
        let (vector_db, graph_db, _alice) = populated_dbs().await;
        let llm = Arc::new(CapturingLlm {
            response_text: "hybrid answer".to_string(),
            ..Default::default()
        });
        let retriever = retriever(vector_db, graph_db, Arc::clone(&llm) as Arc<dyn Llm>);
        let params = SearchParams::default();
        let session = SessionContext::default();

        let context = retriever
            .get_context("what happened?", &params)
            .await
            .unwrap();
        let preview = retriever
            .completion_messages("what happened?", &context, &session, &params)
            .await
            .unwrap()
            .expect("a non-empty context builds a prompt");
        assert!(llm.last_messages.lock().unwrap().is_empty(), "no LLM call");

        retriever
            .get_completion("what happened?", Some(context), &session, &params)
            .await
            .unwrap();
        let sent = llm.last_messages.lock().unwrap().clone();
        assert_eq!(sent[0].content, preview[0].content);
        assert_eq!(sent[1].content, preview[1].content);
    }

    #[tokio::test]
    async fn preference_guidance_is_appended_once_and_last_in_preview_and_completion() {
        let (vector_db, graph_db, _alice) = populated_dbs().await;
        let user = Uuid::new_v4();
        let dataset = Uuid::new_v4();
        crate::user_preferences::upsert_preference_node(
            graph_db.as_ref(),
            &user.to_string(),
            &dataset.to_string(),
            "Prefer terse tables",
            1,
            "",
        )
        .await
        .unwrap();
        let llm = Arc::new(CapturingLlm {
            response_text: "hybrid answer".to_string(),
            ..Default::default()
        });
        let retriever = retriever(vector_db, graph_db, Arc::clone(&llm) as Arc<dyn Llm>);
        let params = SearchParams {
            user_id: Some(user),
            dataset_id: Some(dataset),
            dataset_ids: Some(vec![dataset]),
            personalization: Some(crate::user_preferences::PreferenceConfig {
                enabled: true,
                ..Default::default()
            }),
            ..Default::default()
        };
        let context = retriever
            .get_context("what happened?", &params)
            .await
            .unwrap();
        let preview = retriever
            .completion_messages(
                "what happened?",
                &context,
                &SessionContext::default(),
                &params,
            )
            .await
            .unwrap()
            .unwrap();
        let preview_user = preview.last().unwrap().content.as_str();
        assert_eq!(preview_user.matches("## What this user prefers").count(), 1);
        assert!(preview_user.ends_with("Prefer terse tables"));

        retriever
            .get_completion(
                "what happened?",
                Some(context),
                &SessionContext::default(),
                &params,
            )
            .await
            .unwrap();
        let sent = llm.last_messages.lock().unwrap().clone();
        assert_eq!(
            sent.last().unwrap().content,
            preview.last().unwrap().content
        );
    }

    #[tokio::test]
    async fn a_session_prompt_carries_history_then_context_then_the_guidance_block() {
        let (vector_db, graph_db, _alice) = populated_dbs().await;
        let (user, dataset) = (Uuid::new_v4(), Uuid::new_v4());
        crate::user_preferences::upsert_preference_node(
            graph_db.as_ref(),
            &user.to_string(),
            &dataset.to_string(),
            "Prefer terse tables",
            1,
            "",
        )
        .await
        .unwrap();
        let llm = Arc::new(CapturingLlm {
            response_text: "hybrid answer".to_string(),
            ..Default::default()
        });
        let retriever = retriever(vector_db, graph_db, Arc::clone(&llm) as Arc<dyn Llm>);
        let params = SearchParams {
            user_id: Some(user),
            dataset_id: Some(dataset),
            dataset_ids: Some(vec![dataset]),
            personalization: Some(crate::user_preferences::PreferenceConfig {
                enabled: true,
                ..Default::default()
            }),
            ..Default::default()
        };
        let history = "Previous conversation:\n\nQUESTION: hi\nANSWER: hello\n\n";
        let session = SessionContext {
            session_id: Some("s".to_string()),
            formatted_history: history.to_string(),
            guidance: Some(cognee_session::ActiveContextSelection::preferences_only()),
            ..Default::default()
        };
        let context = retriever
            .get_context("what happened?", &params)
            .await
            .unwrap();
        let messages = retriever
            .completion_messages("what happened?", &context, &session, &params)
            .await
            .unwrap()
            .unwrap();
        // The system prompt is the task template alone.
        assert!(!messages[0].content.contains("Previous conversation"));
        let user_prompt = &messages[1].content;
        let guidance = "## Active session guidance\n\
             Items are listed oldest to newest within each section. \
             When guidance conflicts, prefer the later item.\n\
             ### Preferences\n- Prefer terse tables";
        assert!(
            user_prompt.starts_with(&format!("{history}\n\n")),
            "{user_prompt}"
        );
        assert!(
            user_prompt.ends_with(&format!("\n\n{guidance}")),
            "{user_prompt}"
        );
        assert!(
            !user_prompt.contains("What this user prefers"),
            "{user_prompt}"
        );
        assert_eq!(user_prompt.matches("Previous conversation").count(), 1);
    }

    #[tokio::test]
    async fn get_completion_reuses_provided_context_without_running_lanes() {
        // Empty vector DB: if the lanes ran, the chunk lane would raise NotFound
        // on the missing DocumentChunk_text collection.
        let vector_db: Arc<dyn VectorDB> = Arc::new(MockVectorDB::new());
        let graph_db: Arc<dyn GraphDBTrait> = Arc::new(MockGraphDB::new());
        let llm = Arc::new(CapturingLlm {
            response_text: "reused".to_string(),
            ..Default::default()
        });
        let retriever = retriever(vector_db, graph_db, Arc::clone(&llm) as Arc<dyn Llm>);

        let provided: SearchContext = vec![
            SearchItem {
                id: None,
                score: None,
                payload: json!({ "kind": "chunk", "id": "c1", "text": "provided chunk" }),
            },
            SearchItem {
                id: None,
                score: None,
                payload: json!({
                    "kind": "entity",
                    "id": "e1",
                    "name": "Bob",
                    "description": Value::Null,
                    "type": Value::Null,
                    "edges": []
                }),
            },
        ];

        let output = retriever
            .get_completion(
                "who?",
                Some(provided),
                &SessionContext::default(),
                &SearchParams::default(),
            )
            .await
            .unwrap();

        match output {
            SearchOutput::Text(text) => assert_eq!(text, "reused"),
            _ => panic!("expected text output"),
        }

        let messages = llm.last_messages.lock().unwrap().clone();
        let user = &messages[1].content;
        assert!(user.contains("provided chunk"));
        assert!(user.contains("### Bob"));
    }

    /// A hybrid context with one citable chunk and an entity and a fact whose
    /// payloads would also be citable if the lane filter were missing.
    fn citable_hybrid_context() -> SearchContext {
        let citable = |kind: &str, document: &str, text: &str| SearchItem {
            id: None,
            score: None,
            payload: json!({
                "kind": kind,
                "id": format!("{kind}-1"),
                "document_name": document,
                "chunk_index": 0,
                "text": text,
            }),
        };
        vec![
            citable(
                "chunk",
                "report.pdf",
                "Revenue grew twelve percent in 2024.",
            ),
            citable("entity", "entity.pdf", "Revenue grew twelve percent."),
            citable("fact", "fact.pdf", "Revenue grew twelve percent."),
        ]
    }

    fn with_references() -> SearchParams {
        SearchParams {
            include_references: true,
            ..SearchParams::default()
        }
    }

    fn hybrid_retriever_for_references() -> HybridRetriever {
        retriever(
            Arc::new(MockVectorDB::new()),
            Arc::new(MockGraphDB::new()),
            Arc::new(CapturingLlm::default()),
        )
    }

    #[test]
    fn append_references_cites_only_the_chunk_lane() {
        let retriever = hybrid_retriever_for_references();
        let output = retriever.append_references(
            SearchOutput::Text("Revenue grew twelve percent.".into()),
            &citable_hybrid_context(),
            &with_references(),
        );
        let SearchOutput::Text(text) = output else {
            panic!("expected text output");
        };
        assert_eq!(
            text,
            "Revenue grew twelve percent.\n\nEvidence:\n- chunk 1 of document report.pdf \
             (chunk_id: chunk-1): \"Revenue grew twelve percent in 2024.\""
        );
    }

    #[test]
    fn append_references_is_off_by_default_and_for_structured_answers() {
        let retriever = hybrid_retriever_for_references();
        let context = citable_hybrid_context();
        let answer = || SearchOutput::Text("Revenue grew twelve percent.".into());

        // Flag off: byte-identical.
        let off = retriever.append_references(answer(), &context, &SearchParams::default());
        assert!(matches!(off, SearchOutput::Text(t) if t == "Revenue grew twelve percent."));

        // A response_schema (Python `response_model is not str`) disables it.
        let schema = SearchParams {
            response_schema: Some(json!({ "type": "object" })),
            ..with_references()
        };
        let structured_run = retriever.append_references(answer(), &context, &schema);
        assert!(
            matches!(structured_run, SearchOutput::Text(t) if t == "Revenue grew twelve percent.")
        );

        // A structured answer is never touched.
        let structured = retriever.append_references(
            SearchOutput::Structured(json!({ "answer": "x" })),
            &context,
            &with_references(),
        );
        assert!(matches!(structured, SearchOutput::Structured(v) if v == json!({ "answer": "x" })));
    }

    #[test]
    fn append_references_grounds_each_answer_and_skips_ungrounded_ones() {
        let retriever = hybrid_retriever_for_references();
        let output = retriever.append_references(
            SearchOutput::Texts(vec![
                "Revenue grew twelve percent.".into(),
                "Unrelated zebra answer".into(),
            ]),
            &citable_hybrid_context(),
            &with_references(),
        );
        let SearchOutput::Texts(answers) = output else {
            panic!("expected texts output");
        };
        assert!(answers[0].contains("Evidence:\n- chunk 1 of document report.pdf"));
        assert_eq!(answers[1], "Unrelated zebra answer");
    }

    #[tokio::test]
    async fn a_completion_over_real_lanes_is_cited_from_its_chunk_lane() {
        let (vector_db, graph_db, _alice) = populated_dbs().await;
        let chunk_id = Uuid::new_v4();
        vector_db
            .index_points(
                "DocumentChunk",
                "text",
                &[VectorPoint::new(chunk_id, vec![1.0, 0.0])
                    .with_metadata("id", json!(chunk_id.to_string()))
                    .with_metadata("text", json!("Ownership rules borrow checking"))
                    .with_metadata("document_name", json!("rust-book.md"))
                    .with_metadata("document_id", json!("data-7"))
                    .with_metadata("chunk_index", json!(2))],
            )
            .await
            .unwrap();
        let llm = Arc::new(CapturingLlm {
            response_text: "Ownership drives borrow checking.".to_string(),
            ..Default::default()
        });
        let retriever = retriever(vector_db, graph_db, llm);
        let params = with_references();

        let context = retriever.get_context("ownership", &params).await.unwrap();
        let output = retriever
            .get_completion(
                "ownership",
                Some(context.clone()),
                &SessionContext::default(),
                &params,
            )
            .await
            .unwrap();
        let SearchOutput::Text(text) = retriever.append_references(output, &context, &params)
        else {
            panic!("expected text output");
        };
        assert!(
            text.starts_with("Ownership drives borrow checking.\n\nEvidence:\n"),
            "{text}"
        );
        assert!(
            text.contains(&format!(
                "- chunk 3 of document rust-book.md (data_id: data-7, chunk_id: {chunk_id})"
            )),
            "{text}"
        );
        // Only the chunk-lane row with document metadata is citable.
        assert_eq!(text.matches("\n- ").count(), 1, "{text}");
    }

    #[tokio::test]
    async fn response_schema_selects_structured_output() {
        let (vector_db, graph_db, _alice) = populated_dbs().await;
        let llm = Arc::new(CapturingLlm {
            structured_response: Some(json!({ "answer": "structured" })),
            ..Default::default()
        });
        let retriever = retriever(vector_db, graph_db, llm);

        let params = SearchParams {
            response_schema: Some(json!({
                "type": "object",
                "properties": { "answer": { "type": "string" } }
            })),
            ..SearchParams::default()
        };
        let output = retriever
            .get_completion("q", None, &SessionContext::default(), &params)
            .await
            .unwrap();

        match output {
            SearchOutput::Structured(value) => {
                assert_eq!(value, json!({ "answer": "structured" }));
            }
            _ => panic!("expected structured output"),
        }
    }

    /// The answer is returned conformed to the schema: undeclared keys
    /// dropped, an absent optional field `null`.
    #[tokio::test]
    async fn structured_output_is_conformed_to_the_schema() {
        let (vector_db, graph_db, _alice) = populated_dbs().await;
        let llm = Arc::new(CapturingLlm {
            structured_response: Some(json!({ "answer": "yes", "extra": 1 })),
            ..Default::default()
        });
        let retriever = retriever(vector_db, graph_db, llm);
        let params = SearchParams {
            response_schema: Some(json!({
                "type": "object",
                "properties": {
                    "answer": { "type": "string" },
                    "confidence": { "type": "number" }
                },
                "required": ["answer"]
            })),
            ..SearchParams::default()
        };

        let output = retriever
            .get_completion("q", None, &SessionContext::default(), &params)
            .await
            .unwrap();

        let SearchOutput::Structured(value) = output else {
            panic!("expected structured output");
        };
        assert_eq!(value, json!({ "answer": "yes", "confidence": null }));
    }

    /// An answer that still does not conform is an LLM error naming what
    /// failed; a schema outside the subset is refused before any LLM call.
    #[tokio::test]
    async fn a_non_conforming_answer_or_a_bad_schema_fails() {
        let (vector_db, graph_db, _alice) = populated_dbs().await;
        let llm = Arc::new(CapturingLlm {
            structured_response: Some(json!({ "other": "x" })),
            ..Default::default()
        });
        let retriever = retriever(vector_db, graph_db, llm);
        let with_schema = |schema: Value| SearchParams {
            response_schema: Some(schema),
            ..SearchParams::default()
        };

        let missing = with_schema(json!({
            "type": "object",
            "properties": { "answer": { "type": "string" } },
            "required": ["answer"]
        }));
        let error = retriever
            .get_completion("q", None, &SessionContext::default(), &missing)
            .await
            .unwrap_err();
        assert!(
            matches!(&error, SearchError::LlmError(m) if m.contains("answer: missing required field")),
            "{error}"
        );

        let bad = with_schema(json!({ "type": "object" }));
        let error = retriever
            .get_completion("q", None, &SessionContext::default(), &bad)
            .await
            .unwrap_err();
        assert!(
            matches!(error, SearchError::InvalidResponseSchema(_)),
            "{error}"
        );
    }

    #[tokio::test]
    async fn respects_request_level_top_k_override() {
        let (vector_db, graph_db, _alice) = populated_dbs().await;

        // Index extra DocumentChunk_text rows (aligned with the query vector) so
        // several chunks match. With the default limit (15) every one survives
        // ranking; a request-level chunks_top_k of 1 must truncate the effective
        // limit down to a single chunk — that difference is what proves the
        // override is honored rather than silently ignored.
        for i in 0..3 {
            let extra = Uuid::new_v4();
            vector_db
                .index_points(
                    "DocumentChunk",
                    "text",
                    &[VectorPoint::new(extra, vec![1.0, 0.0])
                        .with_metadata("id", json!(extra.to_string()))
                        .with_metadata("text", json!(format!("{CHUNK_TEXT} {i}")))],
                )
                .await
                .unwrap();
        }

        let llm = Arc::new(CapturingLlm::default());
        let retriever = retriever(vector_db, graph_db, llm);

        // Baseline: without an override the default limit keeps all matching
        // chunks, so more than one chunk comes back.
        let default_context = retriever
            .get_context("query", &SearchParams::default())
            .await
            .unwrap();
        let default_chunks = kinds(&default_context)
            .iter()
            .filter(|k| *k == "chunk")
            .count();
        assert!(
            default_chunks > 1,
            "default limit should return every matching chunk, got {default_chunks}"
        );

        // A per-request chunks_top_k of 1 truncates the effective limit to a
        // single chunk.
        let params = SearchParams {
            chunks_top_k: Some(1),
            ..SearchParams::default()
        };
        let context = retriever.get_context("query", &params).await.unwrap();
        let chunk_count = kinds(&context).iter().filter(|k| *k == "chunk").count();
        assert_eq!(chunk_count, 1);
    }

    #[tokio::test]
    async fn batch_methods_reject_with_invalid_input() {
        let vector_db: Arc<dyn VectorDB> = Arc::new(MockVectorDB::new());
        let graph_db: Arc<dyn GraphDBTrait> = Arc::new(MockGraphDB::new());
        let llm = Arc::new(CapturingLlm::default());
        let retriever = retriever(vector_db, graph_db, llm);

        let queries = vec!["a".to_string(), "b".to_string()];
        let params = SearchParams::default();

        match retriever.get_context_batch(&queries, &params).await {
            Err(SearchError::InvalidInput(message)) => {
                assert_eq!(message, "HYBRID_COMPLETION does not support query_batch.");
            }
            other => panic!("expected InvalidInput, got {other:?}"),
        }

        match retriever
            .get_completion_batch(&queries, None, &SessionContext::default(), &params)
            .await
        {
            Err(SearchError::InvalidInput(message)) => {
                assert_eq!(message, "HYBRID_COMPLETION does not support query_batch.");
            }
            other => panic!("expected InvalidInput, got {other:?}"),
        }
    }

    /// A lone `top_k` (all per-channel knobs `None`) must drive EVERY lane's
    /// limit through the `.or(top_k)` middle layer, not just the chunk lane. Seed
    /// 3 aligned chunks and 3 aligned entities; with the default limit (15) more
    /// than one of each survives, but `top_k = 1` must cap BOTH lanes to exactly
    /// one item. A regression that fed `top_k` only to chunks would leave the
    /// entity lane at its default 15 and return all 3 entities.
    #[tokio::test]
    async fn top_k_drives_all_channel_limits_when_no_per_channel_knob() {
        let (vector_db, graph_db, _alice) = populated_dbs().await;

        // Grow each vector lane to 3 aligned rows (populated_dbs seeds one each).
        for i in 0..2 {
            let extra_chunk = Uuid::new_v4();
            vector_db
                .index_points(
                    "DocumentChunk",
                    "text",
                    &[VectorPoint::new(extra_chunk, vec![1.0, 0.0])
                        .with_metadata("id", json!(extra_chunk.to_string()))
                        .with_metadata("text", json!(format!("{CHUNK_TEXT} {i}")))],
                )
                .await
                .unwrap();
            let extra_entity = Uuid::new_v4();
            vector_db
                .index_points(
                    "Entity",
                    "name",
                    &[VectorPoint::new(extra_entity, vec![1.0, 0.0])
                        .with_metadata("id", json!(extra_entity.to_string()))
                        .with_metadata("name", json!(format!("{ENTITY_NAME} {i}")))],
                )
                .await
                .unwrap();
        }

        let llm = Arc::new(CapturingLlm::default());
        let retriever = retriever(vector_db, graph_db, llm);

        // Baseline: the default limit keeps more than one of BOTH kinds, so the
        // top_k=1 assertions below are non-vacuous.
        let default_context = retriever
            .get_context("query", &SearchParams::default())
            .await
            .unwrap();
        let default_kinds = kinds(&default_context);
        assert!(
            default_kinds.iter().filter(|k| *k == "chunk").count() > 1,
            "default limit should keep >1 chunk, got {default_kinds:?}"
        );
        assert!(
            default_kinds.iter().filter(|k| *k == "entity").count() > 1,
            "default limit should keep >1 entity, got {default_kinds:?}"
        );

        // Only top_k set; every per-channel knob left None.
        let params = SearchParams {
            top_k: Some(1),
            ..SearchParams::default()
        };
        let context = retriever.get_context("query", &params).await.unwrap();
        let ctx_kinds = kinds(&context);
        assert_eq!(
            ctx_kinds.iter().filter(|k| *k == "chunk").count(),
            1,
            "top_k must cap the chunk lane to one item, got {ctx_kinds:?}"
        );
        assert_eq!(
            ctx_kinds.iter().filter(|k| *k == "entity").count(),
            1,
            "top_k must feed the entity lane too, got {ctx_kinds:?}"
        );
    }

    /// The importance-weight boost is applied by default and can be disabled.
    /// Two chunks with IDENTICAL vectors differ only in `importance_weight`
    /// (0.0 vs 1.0). With importance ON (default) the `high` chunk's 1.25 factor
    /// overtakes `low`'s 0.75 despite the one-slot RRF gap; with importance OFF
    /// ranking collapses to pure RRF by vector rank, so `low` (indexed first ->
    /// rank 0) leads and the order flips.
    #[tokio::test]
    async fn get_context_applies_importance_weight_by_default_and_honors_disable() {
        let db = MockVectorDB::new();
        db.create_collection("DocumentChunk", "text", 2)
            .await
            .unwrap();
        // `low` indexed first -> vector_rank 0 (stable tie order in MockVectorDB).
        let low_id = Uuid::new_v4();
        db.index_points(
            "DocumentChunk",
            "text",
            &[VectorPoint::new(low_id, vec![1.0, 0.0])
                .with_metadata("id", json!(low_id.to_string()))
                .with_metadata("text", json!("low importance chunk"))
                .with_metadata("importance_weight", json!(0.0))],
        )
        .await
        .unwrap();
        let high_id = Uuid::new_v4();
        db.index_points(
            "DocumentChunk",
            "text",
            &[VectorPoint::new(high_id, vec![1.0, 0.0])
                .with_metadata("id", json!(high_id.to_string()))
                .with_metadata("text", json!("high importance chunk"))
                .with_metadata("importance_weight", json!(1.0))],
        )
        .await
        .unwrap();

        let vector_db: Arc<dyn VectorDB> = Arc::new(db);
        // Any node at all: an empty graph is rejected before the lanes run.
        let graph = MockGraphDB::new();
        graph
            .add_node_raw(json!({"id": Uuid::new_v4().to_string(), "name": "seed"}))
            .await
            .unwrap();
        let graph_db: Arc<dyn GraphDBTrait> = Arc::new(graph);
        let llm = Arc::new(CapturingLlm::default());
        let retriever = retriever(vector_db, graph_db, llm);

        // (1) Default: importance weighting ON -> high outranks low.
        let default_ctx = retriever
            .get_context("query", &SearchParams::default())
            .await
            .unwrap();
        let default_order = chunk_texts(&default_ctx);
        assert_eq!(
            default_order,
            vec!["high importance chunk", "low importance chunk"],
            "importance-on default must rank the higher-weight chunk first"
        );

        // (2) Disabled: pure RRF -> low (rank 0) leads; order distinct from (1).
        let params = SearchParams {
            use_importance_weight: Some(false),
            ..SearchParams::default()
        };
        let disabled_ctx = retriever.get_context("query", &params).await.unwrap();
        let disabled_order = chunk_texts(&disabled_ctx);
        assert_eq!(
            disabled_order,
            vec!["low importance chunk", "high importance chunk"],
            "importance-off ranking must fall back to pure RRF by vector rank"
        );
        assert_ne!(
            disabled_order, default_order,
            "disabling importance weighting must change the order"
        );
    }

    /// End-to-end truth-subspace re-ranking through the real `get_context`
    /// wiring (`build_truth_context` -> `MockVectorDB` centroid load ->
    /// `get_node_truth_state` -> `rank_chunk_summary_pairs`). Two identical-vector
    /// chunks: `b` is indexed first (RRF rank 0, the baseline winner), `a` second
    /// (rank 1) but carries an aligned truth state at the current epoch. With the
    /// truth weight ON `a`'s 1.25 alignment factor lifts it past `b`; with it OFF
    /// the baseline RRF order (`b` first) stands.
    #[tokio::test]
    async fn truth_subspace_lane_reranks_through_get_context() {
        use cognee_truth_subspace::{TruthCentroidPayload, upsert_centroids};

        let dataset_id = Uuid::new_v4();
        let db = MockVectorDB::new();
        db.create_collection("DocumentChunk", "text", 2)
            .await
            .unwrap();

        // `b` first -> vector_rank 0; `a` second -> vector_rank 1.
        let chunk_b = Uuid::new_v4();
        db.index_points(
            "DocumentChunk",
            "text",
            &[VectorPoint::new(chunk_b, vec![1.0, 0.0])
                .with_metadata("id", json!(chunk_b.to_string()))
                .with_metadata("text", json!("baseline chunk b"))],
        )
        .await
        .unwrap();
        let chunk_a = Uuid::new_v4();
        db.index_points(
            "DocumentChunk",
            "text",
            &[VectorPoint::new(chunk_a, vec![1.0, 0.0])
                .with_metadata("id", json!(chunk_a.to_string()))
                .with_metadata("text", json!("aligned chunk a"))],
        )
        .await
        .unwrap();

        // One centroid slot for the dataset at epoch 3, aligned with the query.
        upsert_centroids(
            &db,
            &[TruthCentroidPayload {
                dataset_id: dataset_id.to_string(),
                slot: 0,
                count: 1,
                truth_epoch: 3,
                updated_at: 0,
                centroid: vec![1.0, 0.0],
                learning_ids: vec![],
            }],
        )
        .await
        .unwrap();

        let vector_db: Arc<dyn VectorDB> = Arc::new(db);

        // Only `a` has an aligned truth state at the current epoch (3); `b` is
        // absent from the graph, so it receives no truth multiplier.
        let graph = MockGraphDB::new();
        graph
            .add_node_raw(json!({
                "id": chunk_a.to_string(),
                "truth_alignment": [1.0],
                "truth_epoch": 3,
            }))
            .await
            .unwrap();
        let graph_db: Arc<dyn GraphDBTrait> = Arc::new(graph);

        let llm = Arc::new(CapturingLlm::default());
        let retriever = retriever(vector_db, graph_db, llm);

        // Truth ON (single dataset in scope): `a` overtakes `b`.
        let truth_on = SearchParams {
            use_truth_weight: Some(true),
            dataset_id: Some(dataset_id),
            ..SearchParams::default()
        };
        let on_ctx = retriever.get_context("query", &truth_on).await.unwrap();
        assert_eq!(
            chunk_texts(&on_ctx),
            vec!["aligned chunk a", "baseline chunk b"],
            "truth weighting must lift the aligned chunk to first"
        );

        // Truth OFF: baseline RRF order (`b` first) stands.
        let truth_off = SearchParams {
            use_truth_weight: Some(false),
            dataset_id: Some(dataset_id),
            ..SearchParams::default()
        };
        let off_ctx = retriever.get_context("query", &truth_off).await.unwrap();
        assert_eq!(
            chunk_texts(&off_ctx),
            vec!["baseline chunk b", "aligned chunk a"],
            "with truth off the baseline RRF order must stand"
        );
    }

    /// The rendered user prompt must carry the three context sections in the
    /// exact order passages -> entities -> facts, each joined by a blank line and
    /// built from the real seeded bodies (not order-blind `.contains`). This pins
    /// the `format_hybrid_context` section ordering + join through the full
    /// `get_completion` render path.
    #[tokio::test]
    async fn get_context_context_sections_in_order() {
        let (vector_db, graph_db, _alice) = populated_dbs().await;
        let llm = Arc::new(CapturingLlm {
            response_text: "answer".to_string(),
            ..Default::default()
        });
        let retriever = retriever(vector_db, graph_db, Arc::clone(&llm) as Arc<dyn Llm>);

        retriever
            .get_completion(
                "what happened?",
                None,
                &SessionContext::default(),
                &SearchParams::default(),
            )
            .await
            .unwrap();

        let messages = llm.last_messages.lock().unwrap().clone();
        let user = &messages[1].content;

        // A single contiguous block: passages, then entities, then facts, each
        // section joined to the next by exactly one blank line.
        let expected = format!(
            "## Relevant passages\n{CHUNK_TEXT}\n\n\
             {ENTITIES_SECTION_HEADER}\n### {ENTITY_NAME}\n- {BULLET_TEXT}\n\n\
             {FACTS_SECTION_HEADER}\n- {FACT_TEXT}"
        );
        assert!(
            user.contains(&expected),
            "user prompt must contain the ordered section block:\n{expected}\n---\nGOT:\n{user}"
        );
    }

    fn retriever_with_template(
        vector_db: Arc<dyn VectorDB>,
        graph_db: Arc<dyn GraphDBTrait>,
        llm: Arc<dyn Llm>,
        user_prompt_template: &str,
    ) -> HybridRetriever {
        HybridRetriever::new(
            vector_db,
            Arc::new(AlignedEmbedding),
            graph_db,
            llm,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            Some(user_prompt_template.to_string()),
            None,
        )
    }

    #[test]
    fn chunk_lane_fusion_resolves_from_the_request() {
        use super::{ChunkLaneFusion, DEFAULT_SUMMARY_LANE_WEIGHT, chunk_lane_fusion};

        let with = |fusion: Option<&str>, weight: Option<f64>| {
            chunk_lane_fusion(&SearchParams {
                chunk_lane_fusion: fusion.map(str::to_string),
                summary_lane_weight: weight,
                ..SearchParams::default()
            })
        };
        let relative = |weight| ChunkLaneFusion::RelativeScore {
            summary_lane_weight: weight,
        };

        assert_eq!(with(None, None), relative(DEFAULT_SUMMARY_LANE_WEIGHT));
        assert_eq!(with(Some("relative_score"), Some(0.25)), relative(0.25));
        assert_eq!(with(None, Some(0.0)), relative(0.0));
        assert_eq!(
            with(Some("reciprocal_rank"), Some(0.25)),
            ChunkLaneFusion::ReciprocalRank,
            "a weight is inert when there is no score to weight"
        );
        assert_eq!(
            with(Some("nonsense"), None),
            relative(DEFAULT_SUMMARY_LANE_WEIGHT),
            "an unspellable knob must not cost an answer"
        );

        // Symmetry with the strategy name above: a weight outside the sane band
        // is clamped and logged, not obeyed and not fatal. A negative weight
        // would make a *better* summary hit lower the pair's score, and an
        // enormous one would erase the chunk lane, which always weighs 1.0.
        use super::SUMMARY_LANE_WEIGHT_RANGE;
        let (min, max) = (
            *SUMMARY_LANE_WEIGHT_RANGE.start(),
            *SUMMARY_LANE_WEIGHT_RANGE.end(),
        );
        assert_eq!(with(None, Some(-1.0)), relative(min));
        assert_eq!(with(None, Some(1e9)), relative(max));
        // The edges themselves are inside the band, not clamped away.
        assert_eq!(with(None, Some(min)), relative(min));
        assert_eq!(with(None, Some(max)), relative(max));
    }

    #[test]
    fn lane_top_k_caps_top_k_but_not_an_explicit_knob() {
        // Python `_hybrid_lane_top_k`: explicit knob verbatim, else
        // min(top_k, 10), else the constructor default.
        assert_eq!(super::lane_top_k(Some(25), Some(15), 5), 25);
        assert_eq!(super::lane_top_k(None, Some(15), 5), 10);
        assert_eq!(super::lane_top_k(None, Some(3), 5), 3);
        assert_eq!(super::lane_top_k(None, None, 5), 5);
    }

    #[tokio::test]
    async fn an_empty_graph_is_an_error_not_an_empty_context() {
        let (vector_db, _graph_db, _alice) = populated_dbs().await;
        let empty_graph: Arc<dyn GraphDBTrait> = Arc::new(MockGraphDB::new());
        let retriever = retriever(vector_db, empty_graph, Arc::new(CapturingLlm::default()));

        let result = retriever
            .get_context("query", &SearchParams::default())
            .await;
        assert!(
            matches!(result, Err(SearchError::NotFound(ref message)) if message.contains("knowledge graph is empty")),
            "got {result:?}"
        );
    }

    #[tokio::test]
    async fn an_empty_context_never_reaches_the_llm() {
        let (vector_db, graph_db, _alice) = populated_dbs().await;
        let llm = Arc::new(CapturingLlm::default());
        let retriever = retriever(vector_db, graph_db, Arc::clone(&llm) as Arc<dyn Llm>);

        let output = retriever
            .get_completion(
                "what happened?",
                Some(Vec::new()),
                &SessionContext::default(),
                &SearchParams::default(),
            )
            .await
            .unwrap();

        assert!(matches!(output, SearchOutput::Texts(ref texts) if texts.is_empty()));
        assert!(llm.last_messages.lock().unwrap().is_empty(), "no LLM call");
    }

    #[tokio::test]
    async fn a_paired_summary_is_carried_but_not_rendered() {
        let (vector_db, graph_db, _alice) = populated_dbs().await;
        let chunk_id = Uuid::parse_str(
            vector_db
                .search_similar("DocumentChunk", "text", &[1.0, 0.0], 1)
                .await
                .unwrap()[0]
                .id
                .to_string()
                .as_str(),
        )
        .unwrap();
        const SUMMARY: &str = "a digest the model would copy verbatim";
        vector_db
            .create_collection("TextSummary", "text", 2)
            .await
            .unwrap();
        let summary_id = Uuid::new_v5(&chunk_id, b"TextSummary");
        vector_db
            .index_points(
                "TextSummary",
                "text",
                &[VectorPoint::new(summary_id, vec![1.0, 0.0])
                    .with_metadata("id", json!(summary_id.to_string()))
                    .with_metadata("text", json!(SUMMARY))
                    .with_metadata("source_chunk_id", json!(chunk_id.to_string()))],
            )
            .await
            .unwrap();

        let llm = Arc::new(CapturingLlm {
            response_text: "answer".to_string(),
            ..Default::default()
        });
        let retriever = retriever(vector_db, graph_db, Arc::clone(&llm) as Arc<dyn Llm>);
        let context = retriever
            .get_context("what happened?", &SearchParams::default())
            .await
            .unwrap();
        assert!(
            context
                .iter()
                .any(|item| item.payload.get("chunk_summary") == Some(&json!(SUMMARY))),
            "the summary is paired onto the chunk item"
        );

        retriever
            .get_completion(
                "what happened?",
                Some(context),
                &SessionContext::default(),
                &SearchParams::default(),
            )
            .await
            .unwrap();
        let user = llm.last_messages.lock().unwrap()[1].content.clone();
        // Python SDK-322: raw passages only.
        assert!(!user.contains(SUMMARY), "{user}");
        assert!(!user.contains("[Passage Summary]"), "{user}");
        assert!(
            user.contains(&format!("## Relevant passages\n{CHUNK_TEXT}")),
            "{user}"
        );
    }

    #[tokio::test]
    async fn the_budget_counts_the_template_actually_in_use() {
        // (1000 - 512 reserved) * 3 chars = 1464 chars for the whole prompt.
        // The default template leaves room for this small context; a template
        // that alone costs more than that leaves none, so nothing fits and the
        // empty context is not sent.
        let (vector_db, graph_db, _alice) = populated_dbs().await;
        let small_window = || {
            Arc::new(CapturingLlm {
                response_text: "answer".to_string(),
                max_context: Some(1000),
                ..Default::default()
            })
        };

        let llm = small_window();
        let output = retriever(
            Arc::clone(&vector_db),
            Arc::clone(&graph_db),
            Arc::clone(&llm) as Arc<dyn Llm>,
        )
        .get_completion(
            "what happened?",
            None,
            &SessionContext::default(),
            &SearchParams::default(),
        )
        .await
        .unwrap();
        assert!(matches!(output, SearchOutput::Text(_)));
        assert!(
            llm.last_messages.lock().unwrap()[1]
                .content
                .contains(CHUNK_TEXT)
        );

        let llm = small_window();
        let long_template = format!("{}\n{{question}}\n{{context}}", "x".repeat(2000));
        let output = retriever_with_template(
            vector_db,
            graph_db,
            Arc::clone(&llm) as Arc<dyn Llm>,
            &long_template,
        )
        .get_completion(
            "what happened?",
            None,
            &SessionContext::default(),
            &SearchParams::default(),
        )
        .await
        .unwrap();
        assert!(matches!(output, SearchOutput::Texts(ref texts) if texts.is_empty()));
        assert!(llm.last_messages.lock().unwrap().is_empty());
    }
}

/// Truth-subspace context tests (P2-07).
///
/// Curated port of Python's `test_hybrid_truth_context.py`. These exercise the
/// private `build_truth_context` glue directly, so they live inline rather than
/// in `crates/search/tests/` — Rust integration tests are a separate crate and
/// cannot reach private methods. All mock-based (seeded `MockVectorDB` via
/// `upsert_centroids`, `MockGraphDB::get_node_truth_state`); no credentials.
#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code — panics are acceptable failures"
)]
mod truth_context_tests {
    use std::sync::Arc;

    use async_trait::async_trait;
    use cognee_embedding::EmbeddingResult;
    use cognee_embedding::engine::EmbeddingEngine;
    use cognee_graph::{GraphDBTrait, MockGraphDB};
    use cognee_llm::{GenerationOptions, GenerationResponse, Llm, LlmResult, Message, TokenUsage};
    use cognee_truth_subspace::{TruthCentroidPayload, upsert_centroids};
    use cognee_vector::{MockVectorDB, VectorDB, VectorPoint};
    use serde_json::json;
    use uuid::Uuid;

    use super::HybridRetriever;

    struct AlignedEmbedding;

    #[async_trait]
    impl EmbeddingEngine for AlignedEmbedding {
        async fn embed(&self, texts: &[&str]) -> EmbeddingResult<Vec<Vec<f32>>> {
            Ok(texts.iter().map(|_| vec![1.0, 0.0]).collect())
        }
        fn dimension(&self) -> usize {
            2
        }
        fn batch_size(&self) -> usize {
            8
        }
        fn max_sequence_length(&self) -> usize {
            128
        }
    }

    struct NoopLlm;

    #[async_trait]
    impl Llm for NoopLlm {
        async fn generate(
            &self,
            _messages: Vec<Message>,
            _options: Option<GenerationOptions>,
        ) -> LlmResult<GenerationResponse> {
            Ok(GenerationResponse {
                content: String::new(),
                model: "test-model".to_string(),
                usage: Some(TokenUsage {
                    prompt_tokens: 0,
                    completion_tokens: 0,
                    total_tokens: 0,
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
            Ok(json!({}))
        }

        fn model(&self) -> &str {
            "test-model"
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn truth_retriever(
        vector_db: Arc<dyn VectorDB>,
        graph_db: Arc<dyn GraphDBTrait>,
        use_truth_weight: bool,
    ) -> HybridRetriever {
        HybridRetriever::new(
            vector_db,
            Arc::new(AlignedEmbedding),
            graph_db,
            Arc::new(NoopLlm),
            None,                   // chunks_top_k
            None,                   // entities_top_k
            None,                   // facts_top_k
            None,                   // max_edges_per_entity
            None,                   // text_summaries_top_k
            None,                   // use_importance_weight
            Some(use_truth_weight), // use_truth_weight
            None,                   // include_global_context_index
            None,                   // global_context_index_top_k
            None,                   // node_name
            None,                   // node_name_filter_operator
            None,                   // system_prompt
            None,                   // system_prompt_path
            None,                   // user_prompt_template
            None,                   // generation_options
        )
    }

    /// Seed a single centroid slot for `dataset_id` (dim-2 centroid).
    async fn seed_centroid(db: &MockVectorDB, dataset_id: Uuid, centroid: Vec<f64>, epoch: i64) {
        let payload = TruthCentroidPayload {
            dataset_id: dataset_id.to_string(),
            slot: 0,
            count: 1,
            truth_epoch: epoch,
            updated_at: 0,
            centroid,
            learning_ids: vec![],
        };
        upsert_centroids(db, &[payload]).await.unwrap();
    }

    /// Seed a DocumentChunk_text vector row aligned with the query direction.
    async fn seed_chunk(db: &MockVectorDB, chunk_id: Uuid) {
        db.create_collection("DocumentChunk", "text", 2)
            .await
            .unwrap();
        db.index_points(
            "DocumentChunk",
            "text",
            &[VectorPoint::new(chunk_id, vec![1.0, 0.0])
                .with_metadata("id", json!(chunk_id.to_string()))
                .with_metadata("text", json!("chunk text"))],
        )
        .await
        .unwrap();
    }

    /// Seed `n` DocumentChunk_text rows aligned with the query direction. The
    /// collection is created once; every row shares the query vector so all are
    /// equally rankable and only the candidate-window limit truncates them.
    async fn seed_chunks(db: &MockVectorDB, n: usize) {
        db.create_collection("DocumentChunk", "text", 2)
            .await
            .unwrap();
        for i in 0..n {
            let chunk_id = Uuid::new_v4();
            db.index_points(
                "DocumentChunk",
                "text",
                &[VectorPoint::new(chunk_id, vec![1.0, 0.0])
                    .with_metadata("id", json!(chunk_id.to_string()))
                    .with_metadata("text", json!(format!("chunk text {i}")))],
            )
            .await
            .unwrap();
        }
    }

    const QUERY_VECTOR: [f32; 2] = [1.0, 0.0];

    #[tokio::test]
    async fn happy_path_loads_centroid_slot_and_truth_state() {
        let dataset_id = Uuid::new_v4();
        let chunk_id = Uuid::new_v4();

        let vdb = MockVectorDB::new();
        seed_centroid(&vdb, dataset_id, vec![1.0, 0.0], 3).await;
        seed_chunk(&vdb, chunk_id).await;
        let vector_db: Arc<dyn VectorDB> = Arc::new(vdb);

        let graph = MockGraphDB::new();
        graph
            .add_node_raw(json!({
                "id": chunk_id.to_string(),
                "truth_alignment": [1.0],
                "truth_epoch": 3,
            }))
            .await
            .unwrap();
        let graph_db: Arc<dyn GraphDBTrait> = Arc::new(graph);

        let retriever = truth_retriever(vector_db, graph_db, true);
        let (q_coords, truth_state_by_id, current_truth_epoch) = retriever
            .build_truth_context(
                true,
                super::DEFAULT_TOP_K,
                &QUERY_VECTOR,
                Some(dataset_id),
                None,
                "OR",
                false,
            )
            .await;

        // 1-centroid basis, DEFAULT_K = 8: cosine([1,0],[1,0]) = 1.0, padded.
        assert_eq!(q_coords, Some(vec![1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]));
        assert_eq!(current_truth_epoch, Some(3));
        let states = truth_state_by_id.expect("truth state present");
        let state = states.get(&chunk_id.to_string()).expect("chunk state");
        assert_eq!(state.truth_epoch, 3);
        assert_eq!(state.truth_alignment, vec![1.0]);
    }

    #[tokio::test]
    async fn fail_open_when_use_truth_weight_off() {
        let dataset_id = Uuid::new_v4();
        let vdb = MockVectorDB::new();
        seed_centroid(&vdb, dataset_id, vec![1.0, 0.0], 3).await;
        let vector_db: Arc<dyn VectorDB> = Arc::new(vdb);

        // Concrete clone shares the call log (Arc-backed) with the dyn handle.
        let graph = MockGraphDB::new();
        let graph_probe = graph.clone();
        let graph_db: Arc<dyn GraphDBTrait> = Arc::new(graph);

        let retriever = truth_retriever(vector_db, graph_db, false);
        let result = retriever
            .build_truth_context(
                false,
                super::DEFAULT_TOP_K,
                &QUERY_VECTOR,
                Some(dataset_id),
                None,
                "OR",
                false,
            )
            .await;
        assert_eq!(result, (None, None, None));
        // Short-circuits before touching the graph at all.
        assert!(
            !graph_probe
                .get_call_log()
                .contains(&"get_node_truth_state".to_string()),
            "graph must not be queried when the knob is off"
        );
    }

    #[tokio::test]
    async fn fail_open_when_no_single_dataset() {
        let vdb = MockVectorDB::new();
        let vector_db: Arc<dyn VectorDB> = Arc::new(vdb);
        let graph_db: Arc<dyn GraphDBTrait> = Arc::new(MockGraphDB::new());

        let retriever = truth_retriever(vector_db, graph_db, true);
        let result = retriever
            .build_truth_context(
                true,
                super::DEFAULT_TOP_K,
                &QUERY_VECTOR,
                None,
                None,
                "OR",
                false,
            )
            .await;
        assert_eq!(result, (None, None, None));
    }

    #[tokio::test]
    async fn fail_open_when_no_centroids() {
        let dataset_id = Uuid::new_v4();
        // No centroids seeded -> load_centroids returns empty -> Ok(None).
        let vector_db: Arc<dyn VectorDB> = Arc::new(MockVectorDB::new());
        let graph_db: Arc<dyn GraphDBTrait> = Arc::new(MockGraphDB::new());

        let retriever = truth_retriever(vector_db, graph_db, true);
        let result = retriever
            .build_truth_context(
                true,
                super::DEFAULT_TOP_K,
                &QUERY_VECTOR,
                Some(dataset_id),
                None,
                "OR",
                false,
            )
            .await;
        assert_eq!(result, (None, None, None));
    }

    #[tokio::test]
    async fn fail_open_on_vector_store_error() {
        let dataset_id = Uuid::new_v4();
        let vdb = MockVectorDB::new();
        // Centroid load goes through `retrieve`, which we make error.
        vdb.set_retrieve_error("boom");
        let vector_db: Arc<dyn VectorDB> = Arc::new(vdb);
        let graph_db: Arc<dyn GraphDBTrait> = Arc::new(MockGraphDB::new());

        let retriever = truth_retriever(vector_db, graph_db, true);
        let result = retriever
            .build_truth_context(
                true,
                super::DEFAULT_TOP_K,
                &QUERY_VECTOR,
                Some(dataset_id),
                None,
                "OR",
                false,
            )
            .await;
        assert_eq!(result, (None, None, None));
    }

    #[tokio::test]
    async fn fail_open_on_graph_error_discards_computed_q_coords() {
        // Centroids + candidate chunk load fine, so q_coords/epoch are already
        // computed; the graph batch call errors. The whole chain must still
        // fail open to (None, None, None) — the single-fail-open-boundary.
        let dataset_id = Uuid::new_v4();
        let chunk_id = Uuid::new_v4();

        let vdb = MockVectorDB::new();
        seed_centroid(&vdb, dataset_id, vec![1.0, 0.0], 3).await;
        seed_chunk(&vdb, chunk_id).await;
        let vector_db: Arc<dyn VectorDB> = Arc::new(vdb);

        let graph = MockGraphDB::new();
        graph
            .add_node_raw(json!({ "id": chunk_id.to_string(), "truth_epoch": 3 }))
            .await
            .unwrap();
        graph.set_truth_state_error("graph down");
        let graph_db: Arc<dyn GraphDBTrait> = Arc::new(graph);

        let retriever = truth_retriever(vector_db, graph_db, true);
        let result = retriever
            .build_truth_context(
                true,
                super::DEFAULT_TOP_K,
                &QUERY_VECTOR,
                Some(dataset_id),
                None,
                "OR",
                false,
            )
            .await;
        assert_eq!(result, (None, None, None));
    }

    #[tokio::test]
    async fn candidate_empty_yields_populated_coords_and_empty_states() {
        // Centroids present, but no DocumentChunk collection -> no candidates.
        // q_coords/epoch stay Some; the state map is Some but empty.
        let dataset_id = Uuid::new_v4();
        let vdb = MockVectorDB::new();
        seed_centroid(&vdb, dataset_id, vec![1.0, 0.0], 3).await;
        let vector_db: Arc<dyn VectorDB> = Arc::new(vdb);
        let graph_db: Arc<dyn GraphDBTrait> = Arc::new(MockGraphDB::new());

        let retriever = truth_retriever(vector_db, graph_db, true);
        let (q_coords, truth_state_by_id, current_truth_epoch) = retriever
            .build_truth_context(
                true,
                super::DEFAULT_TOP_K,
                &QUERY_VECTOR,
                Some(dataset_id),
                None,
                "OR",
                false,
            )
            .await;

        assert_eq!(q_coords, Some(vec![1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]));
        assert_eq!(current_truth_epoch, Some(3));
        let states = truth_state_by_id.expect("empty-but-present state map");
        assert!(states.is_empty());
    }

    /// The truth candidate window must be sized from the request-resolved
    /// `chunks_top_k` threaded down from `get_context`, not the constructor
    /// default. With 5 equally-ranked chunks seeded, a resolved `chunks_top_k`
    /// of 1 caps the window at `1 * 2 = 2` candidates, while the constructor
    /// default (15) would surface all 5 — proving the request override drives
    /// the window in lockstep with the chunk lane.
    #[tokio::test]
    async fn candidate_window_follows_request_resolved_chunks_top_k() {
        let vdb = MockVectorDB::new();
        seed_chunks(&vdb, 5).await;
        let vector_db: Arc<dyn VectorDB> = Arc::new(vdb);
        let graph_db: Arc<dyn GraphDBTrait> = Arc::new(MockGraphDB::new());

        // Constructor default is DEFAULT_TOP_K (15); the request-resolved value
        // passed in is what the window must follow.
        let retriever = truth_retriever(vector_db, graph_db, true);

        // Resolved chunks_top_k = 1 -> window = 2 -> at most 2 candidate ids.
        let narrow = retriever
            .candidate_chunk_ids(1, &QUERY_VECTOR, None, "OR", false)
            .await
            .unwrap();
        assert_eq!(
            narrow.len(),
            2,
            "window must follow the resolved chunks_top_k (1 * 2), not self.chunks_top_k"
        );

        // A wide resolved value surfaces every seeded chunk (window 30 >= 5).
        let wide = retriever
            .candidate_chunk_ids(super::DEFAULT_TOP_K, &QUERY_VECTOR, None, "OR", false)
            .await
            .unwrap();
        assert_eq!(
            wide.len(),
            5,
            "wide window should surface all seeded chunks"
        );
    }
}
