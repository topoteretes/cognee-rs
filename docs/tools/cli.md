# CLI — `cognee-cli`

The command-line binary, built from the [`cognee-cli`](../../crates/cli/) crate.
It drives the full pipeline and is also the on-device (Android) runner. Run
`cognee-cli <command> --help` for the authoritative flag list; the clap
definitions are in [`crates/cli/src/cli.rs`](../../crates/cli/src/cli.rs).

```bash
cargo build --release          # produces target/release/cognee-cli
```

## Subcommands

The **memory API** verbs (`remember` / `recall` / `improve` / `forget`) are the
primary surface; the `add` / `cognify` / `search` commands below them
are the lower-level pipeline they compose. All of these are always built (not
feature-gated).

| Command | Purpose | Notable flags | Feature gate |
|---|---|---|---|
| `remember <data…>` | Store memory: `add` + `cognify` + (by default) `improve`. `<data…>` is inline text and/or file paths; cognify grounds in the configured ontology (`ontology.file_path`) | `-d/--dataset-name` (the `default_dataset_name` setting, `main_dataset`), `--session-id`, `--ontology-mode` (`annotate`/`strict`: overrides `ontology.mode` for this run, see [Ontology](../configuration.md#ontology)), `--no-improve` (default OFF — improve runs by default), `--extractor` (graph extractor for this run: `auto`/`llm`/`gliner`/another registered kind; overrides `GRAPH_EXTRACTOR`; not with `--session-id`), `--content-type code` (each `<data>` is a local code repository, indexed as a code graph with no LLM; not with `--session-id` or `--extractor`), `--index-vectors` (with `--content-type code` only: also embed the code nodes the run rewrites; needs an embedding provider, probed before anything is written; to embed a repository loaded earlier without vectors, forget it and remember it again with the flag), `--tenant-id` | — |
| `recall <query>` | Query memory with auto-routing (session-aware + graph-backed) | `-t/--query-type` (optional — omit to auto-route), `-d/--datasets` (repeatable), `-k/--top-k` (10), `--session-id`, `-f/--output-format` (`pretty`/`json`/`simple`, default `pretty`), `--tenant-id` (strict tenant match; omit = tenant-less data only), `--scope` (repeatable; `code` is the code-graph source), `--code-query` / `--diagram` / `--diagram-out` (with `-t CODE`: run in the `code` source) | — |
| `improve` | Run the improve stages (feedback weights, session/trace bridging, distillation, …) and log one result per stage | `-d/--dataset-name` (the `default_dataset_name` setting, `main_dataset`), `--session-id` (repeatable), `--feedback-alpha` (the `improve.feedback_alpha` setting, `0.1`), `--build-global-context-index[=BOOL]` (force the `global_context_index` stage on or off; absent follows `improve.global_context_index`, default on), `--review-conflicts[=BOOL]` / `--no-review-conflicts` (same for `review_conflicts`, `improve.review_conflicts`, default on), `--build-truth-subspace` (opt in to the `build_truth_subspace` stage; needs `--session-id`), `--tenant-id` | — |
| `forget` | Remove memory (a dataset, a single data item, or everything) | `-d/--dataset-name` \| `--data-id` (UUID; requires `--dataset-name`; conflicts with `--all`) \| `--all`, `--tenant-id` | — |
| `update <data>` | Replace one document of a dataset, **keeping its `data_id`** (the counterpart of Python's `cognee.update()`; Python has no CLI verb for it): its memory is dropped, `<data>` (inline text or a file path) is re-added pinned to the same id, and the document is cognified again. `--data-id` may be a pre-fork (`legacy_id`) id; an id the dataset does not hold fails with "No document found to update" | `--data-id <UUID>` (required), `-d/--dataset-name` (the `default_dataset_name` setting), `--node-set` (repeatable), `--extractor`, `--ontology-file` (comma-separated files allowed; each must exist), `--ontology-mode` (`annotate`/`strict`: overrides `ontology.mode` for this run, see [Ontology](../configuration.md#ontology)), `--tenant-id` | — |
| `add <inputs…>` | Ingest text / file paths / HTTP(S) URLs into a dataset | `-d/--dataset-name` (the `default_dataset_name` setting, `main_dataset`), `--tenant-id` | — |
| `cognify` | Build the knowledge graph from one or more datasets | `-d/--datasets`, `--chunk-size`, `--chunker` (`TextChunker`/`LangchainChunker`/`CsvChunker`/`JsonListChunker`; overrides the `chunk_strategy` setting for the run, see [Chunking](../configuration.md#chunking--tokenizer)), `--ontology-file` (comma-separated files allowed; each must exist), `--ontology-mode` (`annotate`/`strict`: overrides `ontology.mode` for this run, see [Ontology](../configuration.md#ontology)), `-b/--background`, `--llm-max-retries`, `--llm-max-parallel-requests`, `--graph-schema <FILE>` (a custom graph model's JSON Schema; see [the guide](../guides/custom-graph-schema.md)), `--graph-spec <FILE>` (the same model in the spec DSL; not with `--graph-schema`), `--chunk-attachment` (`direct`/`all`; requires `--graph-schema` or `--graph-spec`), `--extractor` (graph extractor for this run: `auto`/`llm`/`gliner`/another registered kind; overrides `GRAPH_EXTRACTOR`, see [Keyless cognify](../configuration.md#keyless-cognify)), `--tenant-id` (strict tenant match; without `--datasets`, the owner's datasets in that tenant) | — |
| `add-and-cognify <inputs…>` | `add` then `cognify` in one step | union of the above; `--tenant-id` applies to both the add and the dataset lookup; `--graph-schema` / `--graph-spec` / `--chunk-attachment` are validated before anything is added | — |
| `search <query>` | Query the graph/vectors | `-t/--query-type` (`GRAPH_COMPLETION`), `-d/--datasets`, `-k/--top-k` (10), `--system-prompt` / `--system-prompt-path`, `--session-id`, `-f/--output-format` (`pretty`/`json`), `--llm-max-retries`, `--tenant-id` (strict tenant match; omit = tenant-less data only), `--code-query` (with `-t CODE`: the code-graph operation as a JSON object), `--diagram` (`mermaid`/`dot`), `--diagram-out` (`.html` page, Graphviz `.svg`/`.png`/`.pdf`, or raw source) | — |
| `export` | Write the graph as a COGX archive that Python cognee can re-import (`cognee.remember(COGXArchiveSource(path))`, or upload the packed tarball to `/api/v1/remember` with `content_type=cogx-archive`) | `-o/--output` (dir; default `<dataset>_cogx`), `-d/--dataset` (**label only — does not scope the export; the whole graph store is written**), `--pack` (also write `<output>.cogx.tar.gz`), `--format` (`cogx`; the only value that round-trips) | — |
| `delete` | Remove data/datasets across all backends. Names and ids must be the acting user's datasets in `--tenant-id` and are deleted by id | `-d/--dataset-name` \| `--dataset-id`, `--data-id` (optionally with a dataset reference: that item in that dataset), `--all` (the acting user's datasets in `--tenant-id`, like Python's `datasets.delete_all` — **not** a store-wide wipe), `-u/--user-id` (the acting user; alone, selects that user's datasets in `--tenant-id`), `--tenant-id` (strict tenant match), `--delete-dataset-if-empty` (with `--data-id`), `--mode` (`soft`/`hard`), `--dry-run`, `-f/--force`. `--enforce-acl` is not available in OSS (no ACL backend) | — |
| `vector-reindex` | Build the ANN index on every vector collection missing one. pgvector only — the index is created per collection, so one can be missing either because it predates the index or because its best-effort build failed (pgvector without the `hnsw` access method, a restricted role, too little `maintenance_work_mem`), which is logged and leaves a working but sequential-scan collection. Online (`CREATE INDEX CONCURRENTLY`) and idempotent, so it does the work rather than reporting first; on any other backend it says so and does nothing | — | — |
| `edge-reindex` | Report, and with `--apply` write, the `EdgeType_relationship_name` vector rows the graph implies but the vector store lacks — the orphans a run killed between cognify's graph write and its vector write leaves behind, which a retry never re-emits (the edge is already in the graph, so it is routed into the claim-only bucket) and the rollback sweeper never reaches (it runs on in-process failures only). Reports by default because the count is free (an id probe embeds nothing) while applying bills one embedding per missing row. The orphan count is per *distinct `EdgeType` point*, not per edge — many edges share one row, and retrieval texts differing only in case, spacing or apostrophes normalise to the same point and are counted once with their edge counts summed. **It is not a crash-damage count**: DLT foreign-key edges, and structural edges (`is_part_of`, `contains`, `made_from`, `is_a`) cognified before cognify stamped them with an `edge_text` sentence, have no row on a healthy graph either — expect a small constant floor, with real crash orphans (sentence-shaped texts) on top. Applying writes the floor too, making those edges rankable instead of always taking the distance penalty, which is what Python's whole-graph `index_graph_edges` does as well. The scan always loads the whole graph into memory; `--limit`/`--resume-after` bound the embedding work, not the read. All backends | `--apply`, `--dataset-id` (**label only — does not scope the scan, and cannot: the point id is hashed from the retrieval text alone, so one row is shared across datasets**), `--limit` (writes only; no effect without `--apply`; must be `>= 1` — a zero budget would report no resume cursor), `--resume-after` (cursor from a previous run; narrows the reported counts too) | — |
| `config get\|set\|unset <key>` | Read/write the persisted JSON config | — | — |
| `run-sequence` | Run a scripted add/cognify/search sequence | — | — |
| `visualize` | Render the graph to a single-file multi-tab HTML page | `-o/--output` (`~/graph_visualization.html`) | `visualization` |
| `bench` | Phase-timed benchmark driver | `--memories`, `--mock-llm`, `--output` | `bench` |

The feature-gated commands are enabled in the default build of `cognee-cli`
(except platform-specific ones). See [architecture.md §feature strategy](../architecture.md#architecture-patterns).

Cloud `serve` / `disconnect` are not part of OSS.

## Memory API

The four primary verbs cover the common workflow end-to-end:

```bash
# Store memory (add + cognify + improve). Inline text and/or file paths.
cognee-cli remember "Cognee turns data into a knowledge graph" ./notes.txt -d my_dataset

# Index a local repository as a code graph (no LLM key needed; needs enola)
cognee-cli remember ./my-repo --content-type code -d code

# Scope a turn to a session (session-backed memory) instead of permanent graph memory
cognee-cli remember "follow-up note" --session-id chat-42

# Query memory — omit -t to let recall auto-route the retrieval strategy
cognee-cli recall "what did we learn about X?" -d my_dataset -k 10

# Enrich memory / bridge sessions
cognee-cli improve -d my_dataset --session-id chat-42

# Remove memory
cognee-cli forget --all
cognee-cli forget -d my_dataset
cognee-cli forget --data-id 00000000-0000-0000-0000-000000000000 -d my_dataset

# Replace a document, keeping its id
cognee-cli update "new content" --data-id 00000000-0000-0000-0000-000000000000 -d my_dataset
```

`remember` with a `--session-id` records session memory; without one it persists
permanent, graph-backed memory. `recall` is session-aware and graph-backed; with
no `-t/--query-type` it auto-routes to a suitable retrieval strategy.

## Lower-level pipeline

The memory verbs compose `add → cognify → search`, which you can also drive
directly for fine-grained control (`remember ≈ add + cognify + improve`;
`recall ≈ auto-routed search`):

```bash
cognee-cli add ./notes.txt "some inline text" -d my_dataset
cognee-cli cognify -d my_dataset
cognee-cli search "what did we learn about X?" -t GRAPH_COMPLETION -d my_dataset -k 10
cognee-cli search "what did we learn about X?" -t HYBRID_COMPLETION -d my_dataset -k 10
cognee-cli search "" -t CODE -d my_code --code-query '{"operation": "neighbors", "name": "create_order"}'
cognee-cli search "" -t CODE -d my_code --code-query '{"operation": "architecture"}' --diagram-out architecture.html
cognee-cli recall "create_order" -t CODE -d my_code --code-query '{"operation": "impact_analysis", "name": "create_order"}'
```

A `cognify` run that the configured failure policy let *complete* despite
per-document failures prints one extra `WARN` line per dataset, naming the
counts and the first ten failed data ids (`… (first 10 of N)` beyond that), and
saying whether a re-run would pick the outstanding documents up. A clean run
prints nothing extra. The run's `COMPLETED` row stays Python's `{}`; the failure
report is the returned result, not a `run_info` key.
Which failures are tolerated at all is the two-axis policy in
[configuration.md](../configuration.md); the default errors the run instead.

The full set of accepted `-t/--query-type` values is the `QueryTypeArg` enum in
[`crates/cli/src/cli.rs`](../../crates/cli/src/cli.rs), which maps onto the
library's [`SearchType`](../../crates/search/src/types/search_type.rs) (see also
`cognee-cli search --help`). `-t CODE` runs the deterministic code-graph
search (`SearchType::Code`), a port of Python's `cognee/cli/code_search.py`:

- `--code-query JSON` names the operation and its arguments (`explore` with
  the query text as seed without it); `--help` lists the fifteen operations.
- `--diagram {mermaid,dot}` adds the result drawn as Mermaid or Graphviz DOT.
- `--diagram-out PATH` writes the diagram after the results are printed: a
  `.html`/`.htm` page that renders Mermaid in a browser (Mermaid loaded from a
  CDN), an `.svg`/`.png`/`.pdf` rendered by Graphviz's `dot` (found on
  `PATH`; a missing `dot` is an error naming it), or the raw source for any
  other extension. Alone it implies `--diagram`, DOT for `.dot`/`.gv` and the
  Graphviz renderings, Mermaid otherwise.

The three need `-t CODE` (a validation error otherwise). The pretty output
prints each operation result as indented JSON under a one-line summary and its
diagram in a ```` ```mermaid ```` / ```` ```dot ```` fence; `-f json` keeps the
diagram inside the payload. `search` runs the CODE type itself; `recall -t
CODE` with any of the three options runs the query in recall's opt-in `code`
source (`--scope code`, replacing any `--scope`), whose facts print the same
way, and without them pins the graph source to `CODE`. `recall --scope code`
alone runs `explore` on the query text. A seed the code graph cannot resolve
is no result in `recall`, and an error in `search` over one dataset. The
hybrid retriever's
tuning knobs are not exposed as CLI flags in Phase 1 — see
[configuration.md §Search — hybrid retriever knobs](../configuration.md#search--hybrid-retriever-knobs).

## `config` subcommand

Reads/writes `~/.config/cognee-rust/config.json`. Keys are the snake_case
`Settings` field names. See [configuration.md §CLI config](../configuration.md#cli-config-subcommand).

```bash
cognee-cli config set llm_max_retries 4
cognee-cli config get llm_model
cognee-cli config unset embedding_endpoint
```

## LLM retries

`--llm-max-retries N` (accepted by `cognify`, `add-and-cognify`, `search`)
overrides the retry count for that run; the persistent default is the
`llm_max_retries` config key (default `3`). The CLI flag wins over the config
value, which in turn is set by `LLM_MAX_RETRIES`.

It governs the **structured-output** retry loop only — the strict-schema,
function-call and JSON-fallback parsing paths — and counts *attempts*, not
re-asks: `3` is three attempts, so at most two corrective re-asks. The transport
retry loop underneath it is a separate knob, `LLM_NETWORK_RETRIES` (config key
`llm_network_retries`, default `2`), which has no CLI flag. They used to share
one value, which multiplied the two ladders into each other.

`0` is accepted for consistency with the env var; every adapter floors the
structured count at `1`, so it means "one attempt, no re-ask". To shorten a
transport ladder that would otherwise keep waiting out its time floor, set
`LLM_MIN_RETRY_SECONDS=0`.

A `run-sequence` step may carry the flag; it applies to that step, and steps
without it fall back to the configured value.

```bash
cognee-cli cognify --llm-max-retries 4
cognee-cli search "What is TechCorp?" --llm-max-retries 4
```

## Logging

The CLI calls `cognee_logging::init_logging` at startup. The env-var surface
(`COGNEE_LOG_*`, `RUST_LOG`/`LOG_LEVEL`, `LOG_FILE_NAME`) is shared with the HTTP
server and bindings and documented canonically in
[configuration.md §logging](../configuration.md#logging). Example — JSON logs to
a custom directory:

```bash
COGNEE_LOG_FORMAT=json COGNEE_LOGS_DIR=/var/log/cognee cognee-cli cognify -d main_dataset
```
