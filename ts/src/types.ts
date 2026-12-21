/**
 * User-facing TypeScript type surface for the cognee SDK.
 *
 * These types are extracted from `native.ts` so that `cognee.ts` and
 * user code can import them without pulling in the full `NativeBindings`
 * interface. `native.ts` re-exports everything from here for backward
 * compatibility.
 */

// ─────────────────────────────────────────────────────────────────────────────
// Phase 3 types
// ─────────────────────────────────────────────────────────────────────────────

/** A single `add` input (discriminated union; see `cogneeAdd`). */
export type CogneeDataInput =
  | { type: "text"; text: string }
  | { type: "file"; path: string }
  | { type: "url"; url: string }
  | { type: "binary"; bytes: Buffer | number[] | string; name: string };

/** Options accepted by `cogneeAdd` / the add phase of `cogneeAddAndCognify`. */
export interface CogneeAddOptions {
  /** Tenant UUID string (multi-tenant scoping); defaults to none. */
  tenant?: string;
}

/** Per-call cognify config overrides (applied on top of the handle config). */
export interface CogneeCognifyOptions {
  tenant?: string;
  chunkSize?: number;
  /** Overlap, in words, between consecutive chunks of the recursive chunker (chunk_strategy RECURSIVE / LangchainChunker, Python's chunk_overlap=10); no other chunker reads it. Must not exceed the splitter's 1024-word chunk size. See CognifyConfig::chunk_overlap in crates/cognify/src/config.rs. */
  chunkOverlap?: number;
  summarization?: boolean;
  /**
   * A custom graph model's JSON Schema (an object, or a string holding one),
   * extracted instead of the default `KnowledgeGraph` — Python's `graph_model`.
   * `{}` means the default model; see
   * docs/guides/custom-graph-schema.md for the schema contract.
   */
  graphSchema?: Record<string, unknown> | string;
  /**
   * The same custom graph model written in the spec DSL (an object, or a
   * string holding one), compiled natively into a `graphSchema` — Python's
   * `cognee.low_level.GraphSchemaSpec`. Not together with `graphSchema`.
   */
  graphSpec?: GraphSchemaSpec | string;
  /**
   * How each chunk links to the custom graph extracted from it: `"direct"`
   * (the root, the default) or `"all"` (every stored node). Requires
   * `graphSchema` or `graphSpec`.
   */
  chunkAttachment?: "direct" | "all";
  /**
   * Index every document's chunks before entity extraction, so chunk
   * searches answer while it runs and a document whose extraction fails
   * keeps its chunks searchable — Python's
   * `cognify(early_chunk_indexing=...)`. Overrides the
   * `cognify.early_chunk_indexing` setting (default `true`) for this call.
   */
  earlyChunkIndexing?: boolean;
  /**
   * How strictly the ontology applies to this run — Python's per-call
   * `ontology_config["ontology_mode"]`: `"annotate"` enriches matched
   * entities only; `"strict"` also drops every extracted entity the ontology
   * does not ground, with its edges. Overrides the `ontology.mode` setting
   * for this call; an unknown value runs as `"annotate"`.
   */
  ontologyMode?: "annotate" | "strict";
  /**
   * Graph extractor for this run — Python's `extractor`: `"auto"` (the
   * LLM when one is usable, else the local GLiNER extractor), `"llm"`,
   * `"gliner"` (alias `"gliner_demo"`) or another registered kind.
   * Overrides `GRAPH_EXTRACTOR`.
   */
  extractor?: string;
}

/**
 * A custom graph model in the spec DSL: entities with typed fields and
 * relations. Mirrors Python's `GraphSchemaSpec`. Every key may be spelled in
 * camelCase (as the cognee frontend writes it) or snake_case (as Python and
 * the docs write it), but not both at once; unknown keys are rejected. See
 * docs/guides/custom-graph-schema.md.
 */
export interface GraphSchemaSpec {
  options?: { autoTypeNodes?: boolean } | { auto_type_nodes?: boolean };
  /** Entity used as the top-level model; defaults to the first entity. */
  root?: string | null;
  /** 1 to 50 entities. */
  entities: GraphEntitySpec[];
}

/** `camel` or `snake`: one spelling of an optional key, never both. */
type EitherKey<Camel extends string, Snake extends string, T> =
  | ({ [K in Camel]?: T } & { [K in Snake]?: never })
  | ({ [K in Snake]?: T } & { [K in Camel]?: never });

/** `camel` or `snake`: one spelling of a required key. */
type OneKey<Camel extends string, Snake extends string, T> =
  | ({ [K in Camel]: T } & { [K in Snake]?: never })
  | ({ [K in Snake]: T } & { [K in Camel]?: never });

/** One entity (node type) of a {@link GraphSchemaSpec}. */
export type GraphEntitySpec = {
  /** An identifier: a letter, then letters, digits or underscores. */
  name: string;
  description?: string | null;
  /** Up to 40 fields. */
  fields?: GraphFieldSpec[];
} & EitherKey<"primaryLabelField", "primary_label_field", string | null> &
  /** Fields embedded for search; empty or unset means `["name"]`. */
  EitherKey<"indexFields", "index_fields", string[] | null> &
  /** Fields that merge equal nodes; unset means `["name"]`, `[]` opts out. */
  EitherKey<"identityFields", "identity_fields", string[] | null>;

/** Accepted for frontend parity; not compiled. */
export interface GraphInverseSpec {
  enabled?: boolean;
  name?: string | null;
  cardinality?: "one" | "many" | null;
}

/** One field of a {@link GraphEntitySpec}, discriminated by `kind`. */
export type GraphFieldSpec =
  | ({
      kind: "primitive";
      name: string;
      required?: boolean;
      description?: string | null;
    } & EitherKey<"primitiveType", "primitive_type", "string" | "number" | "boolean" | "date">)
  | ({
      kind: "enum";
      name: string;
      required?: boolean;
      description?: string | null;
    } & OneKey<"enumValues", "enum_values", string[]>)
  | {
      kind: "relation";
      name: string;
      relation: {
        cardinality?: "one" | "many";
        inverse?: GraphInverseSpec | null;
      } & OneKey<"targetEntityName", "target_entity_name", string>;
      required?: boolean;
      description?: string | null;
    };

/**
 * A data item row. Mirrors `cognee_models::Data` (Serialize).
 *
 * All fields are snake_case (Rust's default `serde` serialization).
 */
export interface CogneeDataRecord {
  id: string;
  name: string;
  raw_data_location: string;
  original_data_location: string;
  extension: string;
  mime_type: string;
  content_hash: string;
  owner_id: string;
  created_at: string;
  updated_at: string | null;
  label: string | null;
  original_extension: string | null;
  original_mime_type: string | null;
  loader_engine: string | null;
  raw_content_hash: string | null;
  tenant_id: string | null;
  external_metadata: string | null;
  node_set: string | null;
  pipeline_status: string | null;
  /**
   * Token count of the item's text, computed by `cognify`. `null` until
   * `cognify` has run on the item: the rows `cogneeAdd` and `cogneeListData`
   * return before that carry `null`, and `cogneeAddAndCognify` returns the
   * count it computed (still `null` for an item cognify could not count,
   * such as one that is blank after trimming).
   */
  token_count: number | null;
  data_size: number;
  last_accessed: string | null;
  importance_weight: number | null;
  /** Owning dataset: rows are dataset-scoped, as in Python. */
  dataset_id: string | null;
  /** Pre-scoping id of a row split off a shared legacy row by migration. */
  legacy_id: string | null;
}

/**
 * Result of `cogneeAdd`.
 *
 * `AddPipeline::add` returns one row per input including duplicates (the
 * duplicate path returns the pre-existing row), so the binding pre-scans the
 * dataset and partitions the result: `added` holds only the items newly created
 * by this call, `deduplicated` holds the ones that already existed. An empty
 * `added` array (`addedCount === 0`) means every submitted item was a duplicate.
 */
export interface CogneeAddResult {
  datasetName: string;
  added: CogneeDataRecord[];
  addedCount: number;
  deduplicated: CogneeDataRecord[];
  deduplicatedCount: number;
}

/** Result of `cogneeCognify` — counts hand-built from the pipeline result. */
export interface CogneeCognifyResult {
  chunks: number;
  entities: number;
  edges: number;
  summaries: number;
  embeddings: number;
  alreadyCompleted: boolean;
  priorPipelineRunId: string | null;
}

// ─────────────────────────────────────────────────────────────────────────────
// Phase 4 types
// ─────────────────────────────────────────────────────────────────────────────

/** All 18 search type wire names (SCREAMING_SNAKE_CASE, matching Rust serde). */
export type SearchTypeString =
  | "SUMMARIES"
  | "CHUNKS"
  | "RAG_COMPLETION"
  | "GRAPH_COMPLETION"
  | "GRAPH_COMPLETION_DECOMPOSITION"
  | "GRAPH_SUMMARY_COMPLETION"
  | "CYPHER"
  | "NATURAL_LANGUAGE"
  | "GRAPH_COMPLETION_COT"
  | "GRAPH_COMPLETION_CONTEXT_EXTENSION"
  | "FEELING_LUCKY"
  | "FEEDBACK"
  | "TEMPORAL"
  | "CODING_RULES"
  | "CHUNKS_LEXICAL"
  | "GRAPH_REPORT"
  | "HYBRID_COMPLETION"
  | "CODE";

/**
 * Recall scope wire names (snake_case). "all" expands to "graph", "session",
 * "trace" and "session_context", keeping a co-supplied "session_first".
 * "code" runs the deterministic code-graph source (see `codeQuery`); it is
 * never implied by "auto" or "all". "graph_context" is a deprecated alias of
 * "graph". The runtime also accepts "tools", which fails with a
 * `VALIDATION_ERROR` as not supported yet, so it is left out of this type.
 */
export type RecallScopeString =
  | "auto"
  | "graph"
  | "session"
  | "session_first"
  | "session_context"
  | "trace"
  | "code"
  | "graph_context"
  | "all";

/** Options accepted by `cogneeSearch`. All fields are optional. */
export interface CogneeSearchOptions {
  /** SCREAMING_SNAKE_CASE search type. Defaults to "HYBRID_COMPLETION". */
  searchType?: SearchTypeString;
  /** Dataset names to restrict the search to. */
  datasets?: string[];
  /** Dataset UUIDs to restrict the search to. */
  datasetIds?: string[];
  /**
   * Tenant UUID string, matching the `tenant` passed to `add`/`cognify`.
   * Scopes `datasets` name resolution: one handle can hold same-named
   * datasets in several tenants, and without this a name may resolve to the
   * wrong one. Omit for the single-tenant default.
   */
  tenant?: string;
  /** Maximum number of results to return. */
  topK?: number;
  /** System prompt override for completion-generating retrievers. */
  systemPrompt?: string;
  /** Session ID for QA history persistence. */
  sessionId?: string;
  /** Filter results by node type. */
  nodeType?: string;
  /** Filter results by one or more node names. */
  nodeName?: string[];
  /** How `nodeName` combines: `"OR"` (any name, default) or `"AND"` (all names). */
  nodeNameFilterOperator?: "AND" | "OR";
  /**
   * Skip the completion and return what the LLM would have received: the
   * response's `user_prompt` / `system_prompt` (the result is the user prompt)
   * for the completion types, else the bare context.
   */
  onlyContext?: boolean;
  /** Combine context from multiple retrieval paths. */
  useCombinedContext?: boolean;
  /** Include verbose diagnostics in the response. */
  verbose?: boolean;
  /** Detect feedback about the previous response before searching. */
  autoFeedbackDetection?: boolean;
  /**
   * Graph searches only: rank the triplets within this many hops of the
   * nearest vector-search hits, not just the edges touching them. A positive
   * integer; larger values load more of the graph.
   */
  neighborhoodDepth?: number;
  /**
   * With `neighborhoodDepth`: expand from at most this many hits, nearest
   * first (all of them when omitted). A positive integer.
   */
  neighborhoodSeedTopK?: number;
  /**
   * Completion searches attach structured `evidence` references (the chunks,
   * graph nodes and edges placed in context; snake_case keys) to the response,
   * and RAG text answers gain an `Evidence:` block. Default `false`.
   */
  includeReferences?: boolean;
  /**
   * Run this search with its own LLM (Python's `llm_config`): `llm.*`
   * settings keyed by their Python names (`llm_provider`, `llm_model`,
   * `llm_api_key`, ...) or canonical keys (`"llm.model"`). It replaces the
   * whole configured LLM section for the call: a setting left out takes the
   * value the environment gave it (as Python's settings model reads it), else
   * its default, never a value set in code.
   */
  llmConfig?: Record<string, unknown>;
  /**
   * Run this search with its own embedding model (Python's
   * `embedding_config`), keyed like `llmConfig` (`embedding_provider`,
   * `embedding_model`, `embedding_dimensions`, ...). Its dimensions must
   * match the configured model's, or the call fails with a
   * `VALIDATION_ERROR`.
   */
  embeddingConfig?: Record<string, unknown>;
  /**
   * Per-retriever knobs, forwarded verbatim to the retriever the search
   * resolves to. Keys are snake_case and retriever-defined; a key the chosen
   * retriever does not know is ignored rather than rejected.
   *
   * The hybrid retriever reads `text_summaries_top_k` here — how many
   * `TextSummary` candidates its chunk lane fuses against the `DocumentChunk`
   * lane, defaulting to the chunk lane's own top-k.
   */
  retrieverSpecificConfig?: Record<string, unknown>;
  /**
   * With `searchType: "CODE"` only: the code-graph operation and its
   * arguments (Python's `code_query`), e.g.
   * `{ operation: "neighbors", name: "create_order" }`. Merged over
   * `retrieverSpecificConfig`; any other search type refuses it.
   */
  codeQuery?: Record<string, unknown>;
  /** User UUID override (defaults to the handle's owner). */
  userId?: string;
}

/** Options accepted by `cogneeRecall`. All fields are optional. */
export interface CogneeRecallOptions {
  /** SCREAMING_SNAKE_CASE search type for the graph retrieval leg. */
  searchType?: SearchTypeString;
  /** Dataset names to restrict graph search to. */
  datasets?: string[];
  /**
   * Dataset UUIDs to restrict graph search to. Takes precedence over
   * `datasets` when both are given; an empty array is no filter.
   * Every entry must be a valid UUID — a malformed one is rejected rather
   * than dropped, so a typo cannot silently widen the query.
   */
  datasetIds?: string[];
  /**
   * Tenant UUID string, matching the `tenant` passed to `add`/`cognify`.
   * Scopes `datasets` name resolution the same way it does for search.
   */
  tenant?: string;
  /** Maximum number of results per source. Defaults to 10. */
  topK?: number;
  /** Automatically select the best search type (defaults to false). */
  autoRoute?: boolean;
  /** Session ID for session-first routing. */
  sessionId?: string;
  /**
   * Recall scope: a single scope string or an array.
   * "auto" (default) → session-first routing when sessionId is set, else graph.
   * "session_first" → the session source, then graph only on a session miss.
   * "session_context" → the session's active context block (see
   * `contextProfile`).
   * "all" → fan out across the four concrete sources.
   * An empty array runs no source and returns no items (Python's `scope=[]`).
   */
  scope?: RecallScopeString | RecallScopeString[];
  /** As `CogneeSearchOptions.neighborhoodDepth`. */
  neighborhoodDepth?: number;
  /** As `CogneeSearchOptions.neighborhoodSeedTopK`. */
  neighborhoodSeedTopK?: number;
  /**
   * As `CogneeSearchOptions.includeReferences`; evidence lands in each
   * normalized result's `metadata.evidence`.
   */
  includeReferences?: boolean;
  /**
   * The profile the "session_context" scope renders: "qa" (default) or
   * "agent". Not validated, as in Python: an unknown profile matches no
   * entries and renders nothing.
   */
  contextProfile?: string;
  /**
   * Stamp the guidance the "session_context" scope returns as used, and
   * archive the unused agent guidance it hides. Default `false`: recall is
   * read-only. Only the caller's own session is written.
   */
  recordContextUsage?: boolean;
  /**
   * When the "tools" scope runs: "always" (default) or "on_empty". Validated
   * on every call (anything else is a `VALIDATION_ERROR`); no effect until
   * that scope exists.
   */
  toolsTrigger?: "always" | "on_empty";
  /**
   * What the `nodeName` values are: a graph node class name such as
   * "Entity". Omitted, the names are node-set tags.
   */
  nodeType?: string;
  /**
   * Scope the graph source to these node names; it then routes only to
   * search types that honour the scope. A graph `nodeType` is honoured by the
   * GRAPH_COMPLETION family and HYBRID_COMPLETION; CHUNKS and RAG_COMPLETION
   * apply node-set names only.
   */
  nodeName?: string[];
  /** How `nodeName` combines: `"OR"` (any name, default) or `"AND"` (all names). */
  nodeNameFilterOperator?: "AND" | "OR";
  /** Keep the graph search's context and graph in its response. */
  verbose?: boolean;
  /**
   * As `CogneeSearchOptions.llmConfig`: the whole recall runs with this LLM,
   * routing included (an LLM without a key answers completion types with
   * context only).
   */
  llmConfig?: Record<string, unknown>;
  /** As `CogneeSearchOptions.embeddingConfig`. */
  embeddingConfig?: Record<string, unknown>;
  /**
   * The operation the "code" scope runs, as `CogneeSearchOptions.codeQuery`
   * (Python's `code_query`), e.g.
   * `{ operation: "impact_analysis", name: "UserService" }`. Without it the
   * scope runs `explore` with the query text as seed. Only valid when
   * `scope` includes "code" (a `VALIDATION_ERROR` otherwise). Its facts are
   * items with `source: "code"`; a seed the code graph cannot resolve
   * contributes nothing, and a refused operation or argument is a
   * `VALIDATION_ERROR` naming its `error_code`.
   */
  codeQuery?: Record<string, unknown>;
}

/**
 * A single item in a `SearchResponse.result` when `kind === "Items"`.
 *
 * Mirrors `cognee_search::SearchItem` (Serialize). `payload` is a
 * heterogeneous JSON object whose shape depends on the search type.
 */
export interface CogneeSearchItem {
  id: string | null;
  /**
   * The retriever's score. For a vector search (`CHUNKS`, `SUMMARIES`, RAG and
   * hybrid context) it is the raw vector distance — cosine distance for the
   * built-in stores — so **lower is better**, as in Python. Graph-edge items
   * carry their triplet distance (also lower is better).
   */
  score: number | null;
  payload: Record<string, unknown>;
}

/** A knowledge-graph node returned in the `context` / `graphs` maps. */
export interface CogneeSearchGraphNode {
  id: string;
  label: string;
}

/** A knowledge-graph edge returned in the `context` / `graphs` maps. */
export interface CogneeSearchGraphEdge {
  source: string;
  target: string;
  relationship: string;
  weight: number | null;
}

/** A named graph (nodes + edges) attached to a `CogneeSearchResponse`. */
export interface CogneeSearchGraph {
  nodes: CogneeSearchGraphNode[];
  edges: CogneeSearchGraphEdge[];
}

/**
 * The discriminated `result` field of `CogneeSearchResponse`.
 *
 * Mirrors the `SearchOutput` enum (`#[serde(tag = "kind", content = "data")]`).
 * When `kind === "Items"`, `data` is `CogneeSearchItem[]`.
 * When `kind === "Text"`, `data` is `string`.
 * When `kind === "Texts"`, `data` is `string[]`.
 * When `kind === "GraphQueryRows"`, `data` is a two-dimensional JSON array.
 * When `kind === "Rules"`, `data` is `Array<{ node_set: string; text: string }>`.
 * When `kind === "Ack"`, `data` is `{ message: string }`.
 * When `kind === "Structured"`, `data` is an arbitrary JSON value.
 */
export type CogneeSearchOutput =
  | { kind: "Items"; data: CogneeSearchItem[] }
  | { kind: "Text"; data: string }
  | { kind: "Texts"; data: string[] }
  | { kind: "GraphQueryRows"; data: unknown[][] }
  | { kind: "Rules"; data: Array<{ node_set: string; text: string }> }
  | { kind: "Ack"; data: { message: string } }
  | { kind: "Structured"; data: unknown };

/**
 * Search response from `cogneeSearch`.
 *
 * Mirrors `cognee_search::SearchResponse` (Serialize, snake_case fields).
 */
export interface CogneeSearchResponse {
  search_type: SearchTypeString;
  result: CogneeSearchOutput;
  context: Record<string, CogneeSearchItem[]> | null;
  graphs: Record<string, CogneeSearchGraph> | null;
  diagnostics: Record<string, unknown> | null;
  datasets: string[] | null;
  only_context: boolean;
  use_combined_context: boolean;
  verbose: boolean;
  /**
   * With `only_context`: the user message the completion would have sent (also
   * the `result`, as `Text`). Null when the retriever sends no single templated
   * prompt or retrieval found nothing — `result` is then the bare context.
   */
  user_prompt?: string | null;
  /** The system message paired with `user_prompt`; set and null together. */
  system_prompt?: string | null;
  /**
   * With `only_context` over several datasets (not combined): each dataset's
   * own prompt, keyed by dataset id like `context`. A dataset with no context
   * has no entry; `user_prompt` is the first dataset's.
   */
  prompts?: Record<string, { user_prompt: string; system_prompt: string }> | null;
}

/**
 * A single recall result item. Mirrors `cognee_search::RecallItem` (Serialize).
 *
 * `source` is one of `"session"`, `"graph"`, `"trace"`, `"session_context"`,
 * `"code"` or `"system"` (snake_case, matching the `RecallSource` serde
 * rename). `content` is a heterogeneous JSON value whose shape depends on the
 * source; a `"session_context"` item carries `{ content, context_profile }`,
 * and a `"code"` item a `CogneeNormalizedResult` without its `source` (kind
 * `"code"`, the operation result under `raw`).
 */
export interface CogneeRecallItem {
  source: "session" | "graph" | "trace" | "session_context" | "code" | "system";
  content: Record<string, unknown>;
  score: number;
}

/** Result returned by `cogneeRecall`. */
export interface CogneeRecallResult {
  /** Source-tagged result items from all contributing sources. */
  items: CogneeRecallItem[];
  /** The search type used for the graph retrieval leg, or null. */
  searchTypeUsed: SearchTypeString | null;
  /** Whether auto-routing was applied. */
  autoRouted: boolean;
  /** The raw graph search response, or null if no graph leg ran. */
  searchResponse: CogneeSearchResponse | null;
  /**
   * One typed entry per graph-source and code-source item in `items` (same
   * order); session and trace items are not included. Additive: `items` is
   * unchanged.
   */
  normalizedResults: CogneeNormalizedResult[];
}

/** Semantic kind of a normalized recall result (`RecallResultKind`). */
export type CogneeResultKind =
  | "graph_completion"
  | "rag_completion"
  | "cypher"
  | "chunk"
  | "summary"
  | "coding_rule"
  | "code"
  | "skill"
  | "natural_language"
  | "temporal"
  | "structured"
  | "unknown";

/**
 * A normalized graph or code recall result. Mirrors
 * `cognee_search::recall_normalize::NormalizedResult` (snake_case keys, as in
 * Python's `SearchResultItem`); a code entry is Python's `ResponseCodeEntry`.
 */
export interface CogneeNormalizedResult {
  kind: CogneeResultKind;
  search_type: SearchTypeString;
  text: string;
  system_prompt: string | null;
  /**
   * The entry's `score`, when its payload carries one: for chunk and summary
   * results the raw vector distance, so **lower is better**.
   */
  score: number | null;
  /**
   * The dataset the entry came from and its name: `null` when it cannot be
   * recovered (a shared-store recall over several datasets whose answers
   * carry no dataset membership).
   */
  dataset_id: string | null;
  dataset_name: string | null;
  /** Provenance: `data_id`, `chunk_id`, `chunk_index`, `document_name` when present. */
  metadata: Record<string, unknown>;
  raw: Record<string, unknown>;
  structured: unknown | null;
  source: "graph" | "code";
}

// ─────────────────────────────────────────────────────────────────────────────
// Phase 5 types
// ─────────────────────────────────────────────────────────────────────────────

/** Options accepted by `cogneeRemember`. */
export interface CogneeRememberOptions {
  /** Session ID — switches to session-memory mode (no graph writes). */
  sessionId?: string;
  /** Run `improve()` after cognify, or on the session in session mode (default true, as in Python). */
  selfImprovement?: boolean;
  /** Tenant UUID string (multi-tenant scoping). */
  tenant?: string;
  /**
   * Graph extractor for the cognify step, as for `cognify`. Not
   * together with `sessionId`.
   */
  extractor?: string;
  /**
   * `"code"` indexes each input, a local code repository path, as a code
   * graph with no LLM (Python `remember(content_type="code")`). Not with
   * `sessionId`.
   */
  contentType?: "code";
  /** With `contentType: "code"`, tags every code node (one `NodeSet` node per name), as in Python. */
  nodeSet?: string[];
  /**
   * With `contentType: "code"`: `false` records a failed repository on its
   * item (`status: "errored"`) instead of rejecting (default `true`).
   */
  raiseOnError?: boolean;
}

/**
 * Terminal status of a `remember` operation. Mirrors the Rust `RememberStatus`
 * enum wire names (`crates/lib/src/api/remember.rs`).
 *
 * The synchronous SDK only ever returns a terminal state; `PipelineRunStarted`
 * exists for symmetry with the async/HTTP background path and is not emitted
 * here.
 */
export type CogneeRememberStatus =
  | "PipelineRunStarted"
  | "PipelineRunCompleted"
  | "PipelineRunErrored"
  | "SessionStored";

/**
 * Per-item information in a `CogneeRememberResult`.
 *
 * Mirrors the Rust `RememberItemInfo` struct (Serialize, snake_case fields).
 * A `contentType: "code"` remember returns {@link CogneeRememberCodeItem}s
 * instead.
 */
export interface CogneeRememberItemInfo {
  id: string | null;
  name: string | null;
  content_hash: string | null;
  /** Token count (`null` when not yet computed). */
  token_count: number | null;
  /** Size of the raw data in bytes (`null` when unknown). */
  data_size: number | null;
  mime_type: string | null;
}

/**
 * One repository of a `contentType: "code"` remember (Python's item dict):
 * each key is present only when set.
 */
export interface CogneeRememberCodeItem {
  kind: "code_repository";
  /** The repository as given, without URL credentials. */
  source: string;
  /** The resolved local directory. */
  path?: string;
  /** The repository's data id. */
  id?: string;
  /** The `code_graph_pipeline` run that built it. */
  pipeline_run_id?: string;
  /** `"errored"` for a failed repository. */
  status?: "errored";
  error?: string;
}

/**
 * Result of `cogneeRemember` / `cogneeRememberEntry`.
 *
 * Mirrors the Rust `RememberResult` struct (Serialize). **Fields are
 * snake_case** — unlike the camelCase surface of `config.get()`, `add`, and
 * `cognify` — because `remember` deliberately preserves Python-SDK wire parity:
 * Python's `RememberResult.to_dict()` is a plain-class dict, not a pydantic
 * alias-converted model, so it emits snake_case keys. The HTTP v2 `remember`
 * DTO makes the same carve-out, and this binding matches it. See
 * issue #46.
 *
 * Both the file/text path (`remember`) and the typed-entry path
 * (`rememberEntry`) return this same shape; every key is always present
 * (`null` when not applicable), so which path ran is read off the populated
 * fields — the graph path fills `dataset_id` / `pipeline_run_id` /
 * `content_hash` / `items`, the session path fills `session_ids` / `entry_type`
 * / `entry_id`.
 */
export interface CogneeRememberResult {
  status: CogneeRememberStatus;
  dataset_name: string;
  dataset_id: string | null;
  session_ids: string[] | null;
  pipeline_run_id: string | null;
  /** Wall-clock seconds the operation took (`null` when not measured). */
  elapsed_seconds: number | null;
  /** Content hash of the first item (`null` on the session path). */
  content_hash: string | null;
  items_processed: number;
  items: (CogneeRememberItemInfo | CogneeRememberCodeItem)[];
  error: string | null;
  /** `"qa"` / `"trace"` / `"feedback"` on the typed-entry path; `null` otherwise. */
  entry_type: string | null;
  /** Typed-entry id from the session manager; `null` on the file/text path. */
  entry_id: string | null;
  /**
   * The automatic `improve()` that followed the remember, when it ran. Absent
   * when it was turned off, declined (`improve_skipped`), failed
   * (`improve_error`), or (session mode) is running in the background.
   */
  improve?: CogneeRememberImprove;
  /** Why the automatic improve failed; the remember itself succeeded. Present only when set. */
  improve_error?: string;
  /** Why a host admission check declined the automatic improve. Present only when set. */
  improve_skipped?: string;
}

/** Python's `ImproveResult` as nested in a `CogneeRememberResult` (snake_case). */
export interface CogneeRememberImprove {
  dataset_id: string | null;
  dataset_name: string;
  session_ids: string[];
  stages: Array<{
    stage: string;
    status: "completed" | "already_completed" | "skipped" | "errored";
    reason: string | null;
    error: string | null;
    counts: Record<string, number>;
    duration_ms: number;
    /** The stage's memify run, as `CogneeImproveStage.run` but snake_case
     * (`pipeline_run_id`, `data_ingestion_info`, …); null otherwise. */
    run: Record<string, unknown> | null;
  }>;
  background: boolean;
  finished: boolean;
  error: string | null;
  status: "completed" | "errored" | "skipped" | "running";
}

/** A typed memory entry for `cogneeRememberEntry`. */
export type CogneeMemoryEntry =
  | {
      type: "qa";
      question?: string;
      answer?: string;
      context?: string;
      feedbackText?: string;
      feedbackScore?: number;
      usedGraphElementIds?: object;
    }
  | {
      type: "trace";
      originFunction: string;
      status?: string;
      memoryQuery?: string;
      memoryContext?: string;
      methodParams?: unknown;
      methodReturnValue?: unknown;
      errorMessage?: string;
      generateFeedbackWithLlm?: boolean;
    }
  | {
      type: "feedback";
      qaId: string;
      feedbackText?: string;
      feedbackScore?: number;
    };

/** Options accepted by `cogneeImprove`. */
export interface CogneeImproveOptions {
  datasetName: string;
  /** UUID of a dataset the caller already resolved (possibly shared with it), as Python's `improve(dataset=<UUID>)`. */
  datasetId?: string;
  sessionIds?: string[];
  feedbackAlpha?: number;
  tenant?: string;
  /** Run the `global_context_index` stage. Omitted follows the `improve.global_context_index` setting (default on); an explicit value wins either way. */
  buildGlobalContextIndex?: boolean;
  /** Run the `review_conflicts` stage. Omitted follows the `improve.review_conflicts` setting (default on); an explicit value wins either way. */
  reviewConflicts?: boolean;
  /** Opt in to the `build_truth_subspace` stage. Default `false`. */
  buildTruthSubspace?: boolean;
  /**
   * Resolve the dataset and validate the options (an unknown or unwritable
   * `datasetId` rejects), then return a `running` result at once
   * (`background: true`, `finished: false`, no stages) and run the improve as
   * a process-wide background task. Wait for it with
   * `waitForBackgroundTasks()`; `close()` waits too. There is no per-run
   * handle. Default `false`.
   */
  runInBackground?: boolean;
}

/** Options of `waitForBackgroundTasks`. */
export interface CogneeWaitForBackgroundTasksOptions {
  /** Bound the wait, in seconds (non-negative); nothing is cancelled when it elapses. */
  timeoutSeconds?: number;
}

/** Result of `waitForBackgroundTasks`. */
export interface CogneeWaitForBackgroundTasksResult {
  /** `false` only when the timeout elapsed with work still running. */
  finished: boolean;
  /** Background tasks still running. */
  pending: number;
}

/**
 * The memify run a completed pipeline-backed improve stage reports (Python's
 * `StageResult.run`, a `PipelineRunCompleted`): the shape HTTP `/improve`
 * returns, with camelCase keys. `pipelineRunId` names the stage's
 * `memify_pipeline` rows in `pipeline_runs`.
 */
export interface CogneeImproveStageRun {
  status: "PipelineRunCompleted";
  pipelineRunId: string;
  datasetId: string;
  datasetName: string;
  payload: null;
  /** One entry: the same run (with `dataIngestionInfo: null` and no
   * `dataIds`) and `dataId: null`, memify running over no `Data` row. */
  dataIngestionInfo: Array<{
    runInfo: Omit<CogneeImproveStageRun, "dataIngestionInfo" | "dataIds"> & {
      dataIngestionInfo: null;
    };
    dataId: null;
  }>;
  /** Always empty. */
  dataIds: string[];
}

/** What one improve stage did (Python's `StageResult`). */
export interface CogneeImproveStage {
  stage: string;
  status: "completed" | "already_completed" | "skipped" | "errored";
  /** Why the stage was skipped (set whenever `status` is `"skipped"`) or had
   * nothing to do (`"already_completed"`). */
  reason: string | null;
  error: string | null;
  /** Integer counts the stage reported, keyed as the stage names them. */
  counts: Record<string, number>;
  /** Wall time of the stage's run; 0 for a stage its gate skipped. */
  durationMs: number;
  /** The stage's memify run: set by `feedback_weights`, `persist_session_qa`,
   * `persist_agent_traces` and `global_context_index` when they complete on an
   * existing dataset; null for every other stage and outcome. */
  run: CogneeImproveStageRun | null;
}

/** Result of `cogneeImprove` (Python's `ImproveResult`, camelCase keys). */
export interface CogneeImproveResult {
  /** The dataset the run worked on; null when it does not exist. */
  datasetId: string | null;
  datasetName: string;
  sessionIds: string[];
  /** One record per improve stage, in registry order. */
  stages: CogneeImproveStage[];
  background: boolean;
  finished: boolean;
  /** Set when a fatal stage aborted the run. */
  error: string | null;
  /** Summary of the stages. */
  status: "completed" | "errored" | "skipped" | "running";
}

/** Target for `cogneeForget`. */
export type CogneeForgetTarget =
  | { kind: "item"; dataId: string; dataset: { name: string } | { id: string } }
  | { kind: "dataset"; dataset: { name: string } | { id: string } }
  | { kind: "all" };

/**
 * Result of a delete operation. Mirrors `cognee_delete::DeleteResult` (Serialize,
 * snake_case fields).
 */
export interface CogneeDeleteResultDetail {
  deleted_datasets: number;
  deleted_dataset_links: number;
  deleted_data: number;
  deleted_storage_files: number;
  deleted_graph_nodes: number;
  /** Distinct graph edges the delete removed (Python's receipt `deleted_edges`). */
  deleted_graph_edges: number;
  deleted_vector_points: number;
  deleted_provenance_nodes: number;
  deleted_provenance_edges: number;
  deleted_orphan_entities: number;
  deleted_orphan_entity_types: number;
  /** `EdgeType` vector points the Hard-mode orphan sweep freed with the edges of the degree-one nodes it removed (SDK-709); 0 for a soft delete. Points the data and dataset cleanups free count in `deleted_vector_points`. */
  deleted_orphan_edge_types: number;
  deleted_pipeline_runs: number;
  cleared_pipeline_statuses: number;
  deleted_search_queries: number;
  pruned_sessions: boolean;
  warnings: string[];
}

/** Result of `cogneeForget`. Hand-built JSON. */
export interface CogneeForgetResult {
  target: string;
  deleteResult: CogneeDeleteResultDetail;
}

/** Options accepted by `cogneeUpdate`. */
export interface CogneeUpdateOptions {
  tenant?: string;
}

/** Result of `cogneeUpdate`. Hand-built JSON. */
export interface CogneeUpdateResult {
  /** The document's id, unchanged by the update. */
  dataId: string;
  deleteResult: CogneeDeleteResultDetail;
  cognifyResult: CogneeCognifyResult | null;
}

/** Options accepted by `cogneePruneSystem`. */
export interface CogneePruneSystemOptions {
  pruneGraph?: boolean;
  pruneVector?: boolean;
  pruneMetadata?: boolean;
  pruneCache?: boolean;
}

/** Result of `cogneePruneSystem`. Hand-built JSON. */
export interface CogneePruneResult {
  dataPruned: boolean;
  graphPruned: boolean;
  vectorPruned: boolean;
  metadataPruned: boolean;
  cachePruned: boolean;
}

/**
 * A dataset row. Mirrors `cognee_models::Dataset` (Serialize, snake_case fields).
 */
export interface CogneeDataset {
  id: string;
  name: string;
  owner_id: string;
  tenant_id: string | null;
  created_at: string;
  updated_at: string | null;
}

/**
 * A data item row as returned by the dataset listing APIs.
 * Alias of `CogneeDataRecord` for backward-compatibility with existing code
 * that references `CogneeData`.
 */
export type CogneeData = CogneeDataRecord;

/**
 * Result of a delete operation.
 * Alias of `CogneeDeleteResultDetail` for backward-compatibility with existing
 * code that references `CogneeDeleteResult`.
 */
export type CogneeDeleteResult = CogneeDeleteResultDetail;

/**
 * Result of `datasets.reembed` (Python's `ReembeddedDataset`, snake_case
 * fields): what a re-embed left the dataset with.
 */
export interface CogneeReembeddedDataset {
  /** The model the dataset is now recorded as embedded with. */
  embedding_model: string;
  /** That model's width. */
  embedding_dimensions: number;
  /** The collections whose vectors were computed again. */
  collections: string[];
  /** Rows this call embedded (fewer when it continued an earlier call). */
  rows_embedded: number;
}

/**
 * A user row. Mirrors `cognee_models::User` (Serialize, snake_case fields).
 *
 * `hashed_password` is intentionally omitted — the Rust SDK does not implement
 * authentication; password handling is delegated to the HTTP/auth layer.
 */
export interface CogneeUser {
  id: string;
  email: string;
  is_active: boolean;
  is_superuser: boolean;
  tenant_id: string | null;
  created_at: string;
  updated_at: string | null;
}

/**
 * Graph element IDs used to produce a Q&A answer.
 * Mirrors `cognee_session::UsedGraphElementIds` (Serialize, snake_case fields).
 */
export interface CogneeUsedGraphElementIds {
  node_ids: string[];
  edge_ids: string[];
}

/**
 * A session Q&A entry. Mirrors `cognee_session::SessionQAEntry` (Serialize,
 * snake_case fields).
 */
export interface CogneeSessionQAEntry {
  id: string;
  session_id: string;
  user_id: string | null;
  question: string;
  answer: string;
  context: string | null;
  created_at: string;
  feedback_text: string | null;
  feedback_score: number | null;
  used_graph_element_ids: CogneeUsedGraphElementIds | null;
  memify_metadata: Record<string, unknown> | null;
}

// ─────────────────────────────────────────────────────────────────────────────
// Phase 6 types
// ─────────────────────────────────────────────────────────────────────────────

/** Options accepted by `cogneeVisualize` / `cogneeVisualizeToFile`. */
export interface CogneeVisualizeOptions {
  /**
   * Absolute path for the output HTML file.  Used only by
   * `cogneeVisualizeToFile`; ignored by `cogneeVisualize`.
   * Defaults to `~/graph_visualization.html` when absent.
   */
  destinationPath?: string;
}

// Cloud-related types (`CogneeServeOptions`, `CogneeServeResult`,
// `CogneeDisconnectOptions`) are not part of this package, along with the
// `serve` / `disconnect` functions that consume them.
