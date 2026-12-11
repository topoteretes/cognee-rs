# Core Concepts

The vocabulary behind cognee-rust: the stores that hold memory, the building
blocks that produce it, and the terms that show up across the API, CLI, and
config. This page is the conceptual map — API/type detail lives in rustdoc
(`cargo doc --no-deps --open`). For *what the system does* see
[operations.md](operations.md); for *how it fits together* see
[architecture.md](architecture.md).

## Architecture: three stores

Cognee keeps memory in three complementary backends. Every cognify run writes to
all three; search reads across them.

| Store | Role | Crate | Default backend |
|---|---|---|---|
| **Relational** | Document tracking, deduplication, provenance/lineage, sessions | [`cognee-database`](../crates/database/) | SQLite via SeaORM (Postgres supported) |
| **Vector** | Semantic similarity over embeddings (chunks, entities, summaries; edges are not embedded) | [`cognee-vector`](../crates/vector/) | LanceDB embedded (brute-force on Android / `:memory:`; pgvector via feature) |
| **Graph** | Entity relationships — the knowledge graph itself | [`cognee-graph`](../crates/graph/) | Embedded Ladybug |

Backend selection and connection settings are covered in
[tools/backends.md](tools/backends.md) and
[configuration.md](configuration.md); the layering is in
[architecture.md](architecture.md).

## Building blocks

### DataPoints

A **DataPoint** is the base storage-layer unit: a structured record that carries
a stable UUID, timestamps, a `type` discriminator, free-form `metadata`, and
provenance fields (`source_pipeline`, `source_task`, `source_node_set`,
`source_content_hash`). Typed graph nodes — `Entity`, `EntityType`, `EdgeType`,
`DocumentChunk`, etc. — embed a DataPoint as their `base`, exposed through the
`HasDataPoint` trait so provenance stamping can walk any node uniformly. When a
DataPoint is indexed, its vector-store payload has the shape of Python's
`IndexSchema` (`index_schema_payload()`): the indexed `text`, a few reference
scalars (`document_id`, `chunk_index`, `source_chunk_id`, …) and the base fields
at their IndexSchema defaults, plus the Rust-only `dataset_id` that
dataset-scoped search filters on. LanceDB stores it without the `metadata` key,
as Python's LanceDB adapter does; pgvector keeps it.
Python's serialization and versioning helpers are mirrored as `to_json_string()`
/ `from_json()`, `to_dict()` / `from_dict()` and `update_version()` (bumps
`version` and refreshes `updated_at`).

Rust: `DataPoint` / `HasDataPoint` in [`cognee-models`](../crates/models/).

### Tasks

A **Task** is one reusable unit of work that transforms data — classify, chunk,
extract, summarize, embed. Tasks come in eight execution flavours (sync/async ×
single/iterator/stream × single-value/batch) so a step can stream, fan out, or
process whole batches. They are composed with optional per-task config
(`TaskInfo`: name, batch size, weight, rate limiter) and the pipeline executor
routes values between them.

Rust: `Task` / `TypedTask` / `TaskInfo` in [`cognee-core`](../crates/core/).

### Pipelines

A **Pipeline** is an orchestrated sequence of Tasks with shared context
(database, graph, vector, cancellation, progress) and a watcher for status
events. The concrete pipelines are:

| Pipeline | What it composes | Crate / entry point |
|---|---|---|
| **add** | ingest → hash → dedup → persist | [`cognee-ingestion`](../crates/ingestion/) (`AddPipeline`) |
| **cognify** | classify → chunk → extract → summarize → index → FK edges | [`cognee-cognify`](../crates/cognify/) (`cognify()`) |
| **search** | route query → retrieve → (optionally) complete | [`cognee-search`](../crates/search/) (`SearchOrchestrator`) |

Pipeline orchestration primitives (`PipelineWatcher`, `ExecStatusManager`,
thread pool) live in [`cognee-core`](../crates/core/). The end-to-end flow is
described in [operations.md](operations.md).

## Key concepts

### Datasets

A **Dataset** is the organizational scope for memory operations: named, owned by
a user, optionally tenant-scoped. Data and DataPoints belong to one or more
datasets (`DataPoint.belongs_to_set`), and add / cognify / search / delete all
operate within a dataset scope. Dataset IDs are deterministic (UUID5 of name +
owner) for cross-SDK reproducibility.

Rust: `Dataset` in [`cognee-models`](../crates/models/); lifecycle helpers in
`DatasetManager` ([`cognee`](../crates/lib/) `api::datasets`).

### Sessions

A **Session** is a temporary memory context — search/answer history and feedback
for a single conversational thread — distinct from permanent, graph-backed
storage. Passing a `--session-id` to `remember` / `recall` scopes a turn to that
session and lets retrieval reuse prior context; omitting it on `remember` persists
input as permanent graph memory (see the memory API in
[operations.md](operations.md)). A completion `search` / `recall` (a retriever
that prepares session turns; not chunks, summaries, Cypher, ...) that omits it
uses the default session when the caller is known and session memory is on
(Python's `resolve_session_id`): `default_session_<dataset_id>` when one
distinct dataset is searched, so separate single-dataset searches never share a
session, else `default_session` (a search over several datasets, or none, is one
logical turn; Python's access-control path would use one session per dataset,
and the HTTP server does, issuing one leg per dataset).
The store backend is pluggable.

Rust: `SessionStore` trait in [`cognee-session`](../crates/session/), with
`FsSessionStore` (crate feature `fs`), `RedisSessionStore` (crate feature `redis`),
and `RelationalSessionStore` backends. Setting `session.store = "fs"` or `"redis"`
requires a `cognee` built with its `session-fs` / `session-redis` feature. Those
features register the store factory and its `session.fs` / `session.redis` config
section; enabling `cognee-session/fs` or `cognee-session/redis` alone does neither.

Next to its Q&A entries and agent trace steps, a session keeps a list of
**session-context rows** (Python's session context): JSON objects with a `"kind"`
field. `"context"` rows are active guidance entries (`SessionContextEntry`:
goals, rules, preferences, lessons); other kinds are feedback records or
internal state rows, such as the `StateRowWatermark` rows the improve stages use
to remember how far they got. Only `"context"` rows are ever rendered
(`coerce_active_context_entries`). `SessionManager::{get,create,update}_session_context_entry`
read and write them on every store (`session_context_entries` table,
`{session_id}.context.json` file, `session_context:{user}:{session}` Redis list);
deleting or pruning a session removes them. The table holds one row per
`(user_id, session_id, entry_id)` (unique index `uq_session_context_entry`, as
Python's `uq_cache_session_context_entry`), so a create of an existing entry id
replaces it in place; a session without a user is the `"default"` user's, as on
the file and Redis stores. `apply_candidate_updates` is the one
writer of guidance entries (confidence ≥ 0.75, at most 280 characters, an exact
duplicate links its new source instead of a second entry); improve's
`extract_agent_context` stage feeds it the `agent`-profile lessons it draws
from the session's trace steps.

**Idempotent capture** (`CaptureStore`, Python's `CAPTURE.md`) gives a QA or
trace entry a client-chosen event id: the relational store commits the entry, a
SHA-256 of the normalized payload and a stable receipt in one transaction
(`session_capture_receipts`, scoped by tenant, user, dataset UUID, session and
event id), so a retried event returns its original receipt instead of a second
entry, and different content under the same id is a conflict. The entry id is
Python's `uuid5` of the scope. QA indexing runs under a 120 s lease with a 60 s
deadline per attempt; receipts keep no captured text, outlive the session, are
swept 90 days after admission (throttled, at most every 15 minutes) and cleared
by prune. Only the relational store on SQLite or Postgres supports it
(`SessionManager::supports_capture`, the `capture_idempotency_v1` capability);
`SessionStore::capture_store` is `None` on every other store.

With **personalization** on (`personalization_enabled`), improve's
`update_user_preferences` stage keeps one internal `UserPreference` node per
user and dataset, with weighted `prefers` edges to the graph nodes the user's
rated answers used and the user's stated preferences as text; graph and RAG
searches by that user rank by those weights and carry that text.

### Node Sets

A **node set** is a tag attached to ingested data and the DataPoints derived from
it, used to categorize and later scope the knowledge base. It is **partially
realized** in Rust today:

- **Tagging at ingest** — `add` accepts a `node_set` (stored on `Data.node_set`
  and propagated to derived DataPoints as `source_node_set`); the pipeline
  executor can attach `node_set` provenance to task outputs (`Tagged` /
  `TaggedMeta` in [`cognee-core`](../crates/core/)).
- **Scoping** — a graph subset can be selected by node *type* and node *name*
  (the graph trait's `get_nodeset_subgraph`, used by search's node-name filter).
  The internal `persist_sessions` step tags cached session data with a fixed
  node set.

Note: this is type/name-based subgraph filtering rather than a fully general
named-node-set query surface; treat node sets as a tagging-and-scoping primitive,
not a finished feature.

### Ontologies

An **ontology** grounds extracted entities in external, structured knowledge.
cognee-rust loads RDF/OWL ontologies (RDF/XML, Turtle, N3, N-Triples, JSON-LD,
TriG, N-Quads) and
uses them for fuzzy entity matching and subgraph enrichment during cognify. The
default is a no-op resolver (no grounding), matching Python's
`ontology_file=None`.

Rust: `OntologyResolver` trait in [`cognee-ontology`](../crates/ontology/), with
`NoOpOntologyResolver` (default) and `RdfLibOntologyResolver`. Enabled per run
via cognify's `--ontology-file`; see [configuration.md](configuration.md).

### Loaders & Chunkers

**Loaders** handle file-format reading at ingest: a loader registry dispatches by
MIME type / extension to per-format loaders (text, PDF, CSV, HTML, image, audio,
and the `unstructured` office formats), most behind feature flags. As in Python,
they run at `add`, which stores the extracted text (an image's vision-LLM
description, an audio file's transcript) and keeps the source file in
`original_data_location`. **Chunkers**
then segment a document into token-bounded pieces through a word → sentence →
paragraph hierarchy, sizing chunks with a pluggable `TokenCounter`
(`WordCounter`, or the feature-gated HuggingFace / tiktoken counters).

Rust: loaders (`LoaderRegistry`, `DocumentLoader`) in
[`cognee-ingestion`](../crates/ingestion/); chunking (`text_chunker`,
`TokenCounter`) in [`cognee-chunking`](../crates/chunking/). Token-counter
selection is configured in [configuration.md](configuration.md).

## See also

- [operations.md](operations.md) — what the pipelines and memory API actually do
- [configuration.md](configuration.md) — env vars and runtime config for every concept above
- [architecture.md](architecture.md) — crate layering and design patterns
- [tools/backends.md](tools/backends.md) — choosing relational / vector / graph backends
- [roadmap/README.md](roadmap/README.md) — what is partial or not yet implemented
