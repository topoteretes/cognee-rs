# Not Yet Implemented

A running list of capabilities that are **intentionally deferred, out of scope, or stubbed** in
cognee-rust. The big parity tracks (the API-gaps and telemetry gap analyses, and the HTTP-server
P0–P8 port) are all complete and their tracking docs have been removed. What remains below is the
set of known gaps that a future contributor might pick up.

Sourced from the surviving design docs and verified against the code as of 2026-06-17. Cross-cutting
*design decisions* that are still open (as opposed to missing features) live in
[open-questions.md](open-questions.md).

## Core pipeline / SDK

These are tracked in the project guide ([`.claude/CLAUDE.md`](../../.claude/CLAUDE.md) → "Not Yet
Implemented") and restated here for one consolidated view:

- **Legacy binary office formats** — text, PDF, CSV, HTML, image, audio, and the modern XML-based
  office formats (DOCX, XLSX/XLS/ODS, PPTX, EPUB, EML, ODT, ODP) are all extracted end-to-end (each
  behind its own feature flag; the umbrella `unstructured` feature is on by default in `cognee`).
  The extractors live in [`crates/ingestion/src/loaders/unstructured/`](../../crates/ingestion/src/loaders/unstructured/)
  and dispatch by extension in
  [`mod.rs`](../../crates/ingestion/src/loaders/unstructured/mod.rs). What is **not** supported is the
  set of legacy binary container formats — `.doc`, `.ppt`, `.rtf`, `.msg` — which are rejected with an
  error pointing the user at the Python SDK or a format conversion. Porting these would mean
  reimplementing OLE/CFB binary parsers; deferred.
- **S3 support** — `DataInput::S3Path` returns an error stub.
- **Direct URL streaming in `DataInput::process_by_chunks()`** — calling `process_by_chunks()`
  directly on `DataInput::Url` returns an unsupported error because URLs must first be fetched and
  canonicalized. Core ingestion is wired: `AddPipeline::add()` resolves HTTP(S) URL inputs, stores
  content and URL metadata, and leaves graph provenance to cognify.
- **Tokenizer features under `--no-default-features`** — `HuggingFaceTokenCounter` and
  `TikTokenCounter` are behind optional feature flags (`hf-tokenizer`, `tiktoken`). Both are in
  `cognee`'s **default** feature set, so a standard build (and CI) includes them; they are only
  absent in `--no-default-features` builds or when the `cognee-chunking` crate is used directly
  without enabling them. Not a gap for default builds — noted only for downstream crates that strip
  defaults.

## Python SDK parity gaps (capabilities not ported)

Surfaced by comparing against the Python cognee documentation (docs.cognee.ai) as of 2026-06-20.
These are features the Python SDK ships that the Rust port does not yet implement (so their absence
from the docs is correct). The four memory-API CLI verbs (`remember` / `recall` / `forget` /
`improve`) were a gap here and are **now implemented** — see [../tools/cli.md](../tools/cli.md).

- **MCP server** — Python ships `cognee-mcp` (usable from Cursor, Claude Code, and other MCP
  clients). There is no MCP crate in the Rust workspace.
- **Local UI** — Python offers a web UI (`cognee-cli -ui` + the `cognee-frontend` app). Rust has only
  the single-file d3.js graph export (`cognee-cli visualize`) — interactive in the browser, but a
  static artifact with no server behind it.
- **LLM / embedding / backend provider breadth** — Python documents many more backends than Rust
  implements:
  - LLM: Rust covers OpenAI-compatible (OpenAI/Ollama/Mistral/Gemini/vLLM/llama.cpp),
    Anthropic (native Messages API), Azure, AWS Bedrock (Converse, `bedrock` feature)
    + `LiteRtAdapter` (Android) — i.e. every provider Python names is now covered,
    though Python reaches the wider LiteLLM catalogue that Rust does not.
  - Embeddings: Python adds Gemini and Mistral; Rust covers ONNX (also reachable as
    `fastembed`), OpenAI-compatible, Ollama, AWS Bedrock (InvokeModel, `bedrock`
    feature), mock.
  - Vector stores: Python adds ChromaDB, Neptune Analytics, Redis, FalkorDB; Rust covers
    LanceDB (embedded, default on non-Android), pgvector, and an in-memory brute-force store
    (Android default + `vector_db_url = ":memory:"` escape hatch). An embedded Qdrant adapter
    is not part of this repository.
  - Graph stores: Python adds Neo4j, Neptune, Memgraph; Rust covers Ladybug/Kuzu (embedded) and
    Postgres (`pggraph`).
- **Structured-output backends** — Python lets you choose LiteLLM + Instructor or BAML for structured
  extraction; Rust uses its own structured-output path in [`cognee-llm`](../../crates/llm/).
- **Entity disambiguation / canonicalization** — Python documents entity disambiguation,
  post-extraction canonicalization, and entity-description consolidation (guides/POCs). Not ported.
- **Hybrid external-metadata producer/backfill** — the query-time consumer is ported: normal and
  DLT passage hits remove raw metadata by default and can expose only caller-allowlisted keys.
  Document chunks now carry their document's metadata (`DocumentChunk.external_metadata`, as
  Python's do), and so does their `DocumentChunk_text` payload (SDK-1828). SDK-1057 still owns
  the `DltRow_text` payload, whose shape is otherwise Python's. Datasets cognified before then
  require re-cognification; SDK-1045 provides no migration or backfill.
- **DLT source ingestion and some DLT graph detail** — cognify produces Python's `DltRow` nodes
  (`DltRow_text`), `SchemaTable` / `SchemaRelationship` nodes (`*_name`, `*_description`) and
  `DltColumn` cell-value nodes (`DltColumn_properties`) from documents whose `external_metadata`
  says `source: "dlt"`. Not ported: running dlt itself (`ingest_dlt_source`, connectors, the
  manifest-based `DltSourceDocument` with one data item per source), `Timestamp` edges from
  temporal cells (`dlt_temporal`), and the per-source table scoping Python records on `SchemaTable`; `document_name`, `source_chunk_id` and `external_metadata` on the `DltRow_text` payload
  (the last is SDK-1057); the `SchemaTable` primary key (its row count and Python's
  description wording are written, counting the rows of the batch cognified); `DltRow`,
  `DltColumn`, `SchemaTable` and `SchemaRelationship` colors and stages in the visualization
  (Python colors `DltRow` `#0DFF00`; Rust renders these nodes with the default color and stage).
  Cell values that Python and serde_json render differently (floats such as `1e20`) can get a
  different `DltColumn` id; booleans are rendered `True` / `False` as Python does. Datasets cognified before DLT rows moved to `DltRow_text` need
  a re-cognify; there is no migration.
- **No Rust entry point deletes a single session, so the turn lock has no production caller.**
  Python takes `session_turn_lock` in its `delete_session` lifecycle function (behind
  `DELETE /api/v1/sessions/{id}`), together with the improve claim and the relational and vector
  clean-up. Rust has no such lifecycle function or route. `SessionManager::delete_session` waits for
  the turn lock (when a user and session are given, as Python) and holds it across the store
  delete, but nothing in the library, bindings or server calls it; whole-store prunes
  (`DeleteScope::All`, `prune_system`) go straight to the store and take no lock. Whoever adds a
  session lifecycle delete must take `cognee_session::lock_session_turn` across the store,
  relational and vector clean-up. A caller that already holds the lock for that session must
  release it first. Single process, as Python.

## improve() — deferred stages (partial implementations)

`improve()` runs Python's nine stages in order and reports one `StageResult`
each. Not yet ported — they report a skip reason instead of running:

- **`review_conflicts`** — skipped `turned_off` when switched off (per call, or
  `improve.review_conflicts`, default on), then `no_llm_configured`, then
  `edge_evidence_disabled` (`cognify.edge_evidence_enabled` off), then `not_ported` (SDK-1038).

Improve settings that exist but are not read by any stage yet: `improve.trace_window_steps`,
`improve.trace_windows_per_run` (SDK-1047), `improve.distill_max_batches_per_run` (SDK-1049) and
`improve.effective_date_key` (SDK-1038). Python's host admission check for the automatic improve
(`register_auto_improve_admission`) is not ported.

Partial stages:

- **`extract_agent_context`** — the improve stage is ported; the trace-write hooks are not.
  Python also extracts on every trace write while automatic session context is on (a no-LLM
  `failure_lessons` lesson per errored step, and an LLM batch every 10 traces), inside
  `SessionManager.add_agent_trace_step`; Rust's `add_agent_trace_step` stores the step only, so
  lessons appear when `improve()` runs. The passes exist as `cognee_session::
  extract_live_agent_context` / `extract_pending_agent_context`. The rendered session guidance
  block (`cognee_session::build_active_context_block`, SDK-1045) is ported and served on
  session searches for the `qa` profile; the `agent` profile renders through the same builder
  and is returned by recall's `session_context` scope, but nothing serves it into a prompt
  yet.
- **Recall `session_context` owner** — the `session_context` scope (SDK-1040) renders the
  caller's own entries. Python first resolves the session's cache owner
  (`_resolve_session_cache_user_id`), so a caller with read access to another user's session
  dataset sees that user's guidance; that lands with SDK-1040 P3.
- **`TRIPLET_COMPLETION` preference lines** — Python treats it as an alias of
  `GRAPH_COMPLETION`, whose session guidance merges the user's durable preference lines into
  the `Preferences` section. Rust's `TripletRetriever` has no graph store to read preferences
  from, so its guidance carries the stored session entries only.
- **`update_user_preferences`** — ported. Differences: a retired `prefers` edge is always
  deleted through `GraphDBTrait::delete_edge_triples` (every adapter has one, so Python's
  neutral-rewrite fallback for backends without it is not ported); the prune still skips rows at
  exactly neutral, as Python's does, so a neutral row an older build wrote stays (it carries no
  ranking signal); and the node is always written in full (every adapter's node write is an upsert). The feedback rows
  that infer ratings (`referenced_qa_rating`) and the `preferences`-section entries that become the preference
  text are written by the session-turn analysis (`prepare_session_turn`), which is ported
  (SDK-1045): generative session searches write them, and an explicit `feedback_score`
  (`add_feedback`) remains a rating source. Stored entries of either kind are honoured.
  The rendered session guidance block is ported (SDK-1045): an answered turn records the
  entries it served as `used_session_context_ids`, so the next turn's served-context ratings
  apply.
- **Personalized retrieval** — graph completions (triplet ranking) and RAG completion (chunk
  re-ranking, preference text as guidance) read the preferences, including hybrid chunk ranking
  and hybrid completion/preview guidance (SDK-1045). On a session search the preference lines
  are the `Preferences` section of the session guidance block, as in Python; a sessionless
  search carries the standalone preference block. RAG scores are similarities in
  Rust; the re-rank takes each back to Python's distance space (`1 - score`) and scales that,
  so the order matches Python's. A RAG completion's turn records its chunks' ids, so ratings
  can weight chunks.

- **`global_context_index`** — on by default (`improve.global_context_index`; per-call `build_global_context_index` overrides it either way); builds Python's
  default `from_entities` index. Differences: a document's name comes from its data item
  (`name`, else the basename of `raw_data_location`) because Rust chunks carry no
  `document_name`; the LLM method ports only the default `bucketing_strategy="vector"`
  (the experimental graph bucketing is not ported); index edges are not stamped with a
  dataset source ref (Rust's ownership ledger is relational; the nodes' rows carry the
  dataset). Its `already_completed` watermark: unlike Python, which narrows the
  change check to the dataset under backend access control, every dataset's pipeline runs count.
  A host's `improve_pipeline` rows never count: an improve counts through the `improve` row it
  records after a stage that may have written, so an index-only improve is not a change (Python
  counts every non-noop improve). Both graph and hybrid completion can consume the index.

- **`persist_agent_traces`** — trace steps whose `session_feedback` field is non-empty are
  collected and run through the standard `add → cognify` path (tagged to the
  `"agent_trace_feedbacks"` node set), all sessions as one document. There is no per-session
  trace watermark (`windows`, `sessions_stuck`) yet (SDK-1047); a run with no trace feedback reports
  `already_completed: no_new_trace_steps`. Per-step provenance metadata is stored as graph nodes in
  *neither* SDK — a shared future enhancement rather than a parity gap.

- **`persist_session_qa` / `distill_sessions`** — no Q&A or distillation watermark yet
  (SDK-1047 / SDK-1049): the watermark rows exist (`cognee_session::SESSION_PERSIST_WATERMARK`,
  `distill_watermark`, on the session-context store) but no stage reads or advances them yet, so
  every run persists and distills the sessions' full Q&A, and
  `distill_sessions` reports no `entries_uncurated` count. (Its session summaries,
  `session_summary_v1`, do keep their own watermark, `session_summary:<dataset_id>`.)

## Intentional divergences from Python (hybrid search and session turns)

Differences from the Python SDK that are deliberate, not gaps (SDK-1045):

- **One logical session turn per multi-dataset search.** Python runs one session turn per
  dataset leg of a fan-out; Rust prepares, answers and commits one turn across the whole
  fan-out, so the session holds one QA row and one analysis commit per search.
- **Served-context ratings are gated on the previous answer's lineage.** Python's
  `apply_served_context_ratings` rates any session-context entry of kind `context`; Rust only
  rates entries stamped on the previous answer (`used_session_context_ids`), so a model cannot
  increment arbitrary rows. Counters accumulate per turn as in Python.
- **`last_served_at` is stamped after the answer is recorded.** Python stamps while it builds
  the guidance block, so a concurrent turn that turns out to be an acknowledgement, a sequential
  turn whose LLM call then fails, and the intermediate rounds of a CoT search are all stamped
  there. Rust stamps only the entries of an answered turn, in `save_session_turn`; the other
  cases leave the entries unstamped.
- **Graph items carry no edge object id.** Python identifies a graph edge by its `edge_object_id`,
  so two parallel edges with the same triple stay distinct when two retrievals are merged. Rust's
  ranked triplets carry none, so the merge identifies an edge by `(source, relationship, target,
  directed)` and collapses parallel edges with the same triple.
- **TEMPORAL honours `include_global_context_index`.** Python's TEMPORAL retriever factory does
  not pass the flag through; Rust forwards it, as it does for the other hybrid searches.
- **Temporal window expansion re-projects external metadata.** Rust runs the expanded window's
  hits through the same metadata projection as every other hybrid result; Python returns the
  raw metadata there.

## Intentional divergences from Python (delete)

Differences in how a delete removes graph edges whose endpoints both survive (SDK-1565; see
[`crates/delete/README.md`](../../crates/delete/README.md#graph-edges-between-surviving-entities)):

- **Older ledger rows leave the edge until an endpoint goes.** Rust removes such an edge with
  the last *per-document* ledger row naming it, as Python removes it with its last source ref.
  Rows that do not say who else holds the edge never remove it directly: nil-`data_id` rows,
  rows Python wrote (one per edge, first writer wins) and Rust rows from before per-document
  ids (SDK-1694 O6). On such a store the edge stays until a later delete takes an endpoint.
- **Ontology edges stay until an endpoint goes.** An ontology edge's ledger row never removes
  the edge directly: on a store from before SDK-1694 O5a it can be the one row of an edge later
  documents also produced, and it looks like a per-document row. Python removes the edge with the
  last looking-up document's source ref.
- **Rows written under another tenant** match no key the delete tries (none, the dataset's
  tenant), so their edge stays; the delete and the run sweep report how many such edges stayed.
- **`GraphDBTrait::delete_edge_triples` has a working default** (delete the source node,
  re-add it, restore its other edges) where Python's interface default raises
  `UnsupportedProvenanceCapability`. Python's callers have a fallback (the ledger delete path,
  the neutral `prefers` rewrite); Rust's have none, so every caller can rely on the method. No
  adapter shipped here uses the default.

Where a delete runs the hard-mode degree-one sweep (SDK-1566; see
[`docs/operations.md`](../operations.md#forget)). Python never sweeps on a production path:
`datasets.delete_data` always deletes soft and `empty_dataset` has no sweep.

- **`cleanup_unused_data` deletes hard.** Python passes `mode="hard"` there, but the mode is
  ignored. Rust keeps hard because collecting orphans is what cleanup is for, and the sweep
  removes only degree-one nodes no ledger row names (cognee-rs #496).
- **An explicit hard request is honoured** (`DeleteMode::Hard`, the CLI's `--mode hard`, a
  binding `delete_data` with `softDelete: false`) until SDK-734 decides whether Python rejects
  `mode="hard"`. `DatasetManager::empty_dataset` and `delete_all` delete soft, as Python does.

## HTTP server

`cognee-http-server` is not in this repository; its known gaps (server, notebook
execution, auth) and open design questions left with it.

## Telemetry / observability

The eight telemetry gaps are closed (OTLP export, `send_telemetry`, pipeline-run status, etc.). What
remains for a future initiative:

- **OpenTelemetry metrics export** — only traces are emitted today. Counters/histograms
  (pipeline-run duration, search latency, embedding-batch sizes) via an
  `SdkMeterProvider` over the same OTLP endpoint are not implemented.
- **In-crate search-lifecycle test** — the `cognee.search EXECUTION STARTED/COMPLETED` event pair is
  covered by the cross-SDK byte-parity harness but has no in-crate mockito test. Low-priority
  follow-up.

## Logging

From [observability/](../observability/) and the logging crate:

- **Size-based log rotation** — only daily time-based rotation is implemented
  (`tracing-appender::RollingFileAppender`); Python's 50 MB size-based rotation is not matched.

## Language bindings — TypeScript / Node (`ts/`)

The Phase-3 pipeline ops (`cogneeAdd` / `cogneeCognify` / `cogneeAddAndCognify`) accept a
discriminated-union `dataInput` (`{ type, … }`). The supported variants track what
`DataInput` flows end-to-end today:

- **`text` / `file` / `binary`** — fully supported (`binary` requires a `name`, used for MIME
  detection; `bytes` may be a base64 string, a byte array, or a Node `Buffer`).
- **`url`** — accepted and marshalled to `DataInput::Url`. The normal add pipeline resolves HTTP(S)
  URLs; only callers that bypass the pipeline and invoke `DataInput::process_by_chunks()` directly
  hit the direct-streaming gap above.
- **`s3`** — rejected at the boundary with an `UNSUPPORTED` error (`DataInput::S3Path` is a stub).
- **Recursive `dataItem`** (`DataInput::DataItem`) — out of scope for the v1 binding; rejected with
  an `UNSUPPORTED` error.

`cogneeAdd` returns one record per input including duplicates (the pipeline's duplicate branch
returns the pre-existing row), so the binding partitions the result into `added` (newly created) vs
`deduplicated` (already existed) by data id (dedup reuses the dataset's existing row); there is no in-pipeline "drop duplicates
from the result" behavior to rely on.

## Cloud sync

- **`POST /api/v1/sync` — no-op stub.** `crates/cloud/src/sync.rs::run_background()` marks the
  operation started, ticks a progress counter from 0 → 100 %, and marks it completed with zero
  records/bytes transferred. No data is actually moved. The HTTP wire contract accepts the request
  and returns a well-formed response, but the reported transfer totals are always zero. The full
  diff/upload/download/cognify orchestration is deferred. This gap is documented in the
  `run_background` rustdoc.

## Session stores

- **`FsSessionStore` has no Python counterpart.** The Rust `FsSessionStore`
  (`crates/session/src/fs_store.rs`) stores sessions as plain JSON files at
  `{base_dir}/{user_id}/{session_id}.json` — one JSON array of `QaEntry` objects per file
  (an id that could leave `base_dir` or alias another kind of file, such as `..`, one with a `/`
  or NUL, or one ending in `.traces`, is stored under a `%`-escaped name; every other id is used
  verbatim, and on Windows ids with reserved characters or device names are escaped as well).
  Python has no filesystem cache adapter: its cache backends are Redis, tapes and
  sqlite/turso/postgres (topoteretes/cognee@351fc3274
  `cognee/infrastructure/databases/cache/get_cache_engine.py:116-172`). The *entry shape* matches
  Python's `SessionQAEntry` (field names and JSON types), but the file layout is a Rust-only
  contract that no Python process reads. For cross-process or cross-SDK session sharing, use the
  `SeaOrm` or `Redis` session store backends instead.

## Visualization

The multi-view frontend now ships: the Graph / Schema / Memory / Semantic tabs and the inspector
panel are rendered from the same six JS view modules Python uses, vendored verbatim (see
`crates/visualization/assets/README.md` for the resync rule). Three payload gaps remain.

- **Search-event timeline is always empty.** Python passes `search_events or []` into the story
  view from `visualization/session_events.py`; that module has no Rust counterpart, so the
  `__SEARCH_EVENTS__` payload is hard-coded `[]` and the story view's event lane renders empty.

- **Semantic map renders its empty state.** Python computes 2-D node positions and clusters
  best-effort (PCA + seeded k-means over stored embeddings). Rust cannot: `cognee_vector::SearchResult`
  exposes no `vector` field, so persisted embeddings are not readable back, and the workspace has no
  PCA/SVD or seeded k-means. Both payloads are `null` — the same state Python's own blanket
  `except Exception` fallback reaches, so `semantic_map.js` shows its documented empty state rather
  than breaking.

- **The page is not offline-self-contained.** The vendored `template.html` loads d3 v7 and the Inter
  font from a CDN, exactly as Python does. Rendering therefore needs network access on first load.
  This is upstream behaviour, not a Rust-side regression, but it does mean "self-contained HTML" now
  means "single file", not "zero external fetches".

## Cross-SDK parity harness

The HTTP parity harness shipped, then left this repository with
`cognee-http-server`; what remains here is the CLI/DB lane. Follow-ups noted in its
(now-removed) design doc:

- **Per-endpoint OpenAPI snapshots** — an informational `openapi.python.json` reference snapshot
  used to be committed here; it left with the rest of the HTTP parity lane, and
  per-endpoint golden snapshots are no longer tracked here.
- **`--quick` LLM-mock mode** — LLM-dependent parity tests can take 60s+; a mocked fast mode was
  proposed but not built.
- **TLS path testing** — the suite runs over plain HTTP only.
