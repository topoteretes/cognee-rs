# cognee-ts

Node.js bindings for the [cognee-rs](https://github.com/topoteretes/cognee-rs)
AI-memory SDK, built with [Neon](https://neon-bindings.com/).

Cognee transforms raw text, files, and URLs into a persistent, queryable knowledge graph.
The high-level API is **remember** (ingest + extract in one call) → **recall** (source-aware
retrieval). These wrap the lower-level **add** → **cognify** → **search** stages, which remain
available when you need finer control.

## Installation

```bash
npm install @cognee/cognee-ts
```

## Quick start

```ts
import { init, Cognee } from '@cognee/cognee-ts';

// Boot the Rust async runtime (call once at process start).
init();

const c = new Cognee({
  llmModel:   "gpt-4o-mini",
  llmApiKey:  process.env.OPENAI_TOKEN,
});

// Warm up engines (builds embedding model, resolves default user).
await c.warm();

// Ingest content and extract a knowledge graph in one call.
await c.remember({ type: "text", text: "The quick brown fox jumps over the lazy dog." }, "demo");

// Recall an answer with source-aware routing.
const recall = await c.recall("What does the fox do?");
console.log(recall.searchResponse?.result?.data);
```

### Closing the handle

`close()` releases what the handle opened — most visibly the relational
connection pool, which for SQLite means the `-wal`/`-shm` sidecar files next to
the database. It is synchronous, so the directory holding them can be deleted as
soon as it returns, and it is idempotent. Operations attempted afterwards reject
with a "handle is closed" error rather than silently reopening the database.

The handle is a disposable, so `using` closes it at the end of the scope
(TypeScript 5.2+ / Node 20.11+):

```ts
using c = new Cognee(settings);
await c.warm();
// closed here
```

```ts
const c = new Cognee(settings);
try {
  await c.warm();
} finally {
  c.close();
}
```

A handle that is garbage-collected without an explicit `close()` still gives its
resources back, so a forgotten handle does not leak for the life of the process —
but only `close()` is deterministic about *when*, which matters if the process is
about to exit.

Fully-annotated runnable examples are available in the [`examples/`](examples/) directory.

| Example | npm script | What it covers |
|---|---|---|
| [`remember-recall.ts`](examples/remember-recall.ts) | `npm run example` | High-level remember → recall pipeline |
| [`add-cognify-search.ts`](examples/add-cognify-search.ts) | `npm run example:add-cognify-search` | Lower-level add → cognify → search pipeline |
| [`datasets.ts`](examples/datasets.ts) | `npm run example:datasets` | Dataset listing, status, deletion |
| [`sessions.ts`](examples/sessions.ts) | `npm run example:sessions` | QA history and feedback |
| [`config.ts`](examples/config.ts) | `npm run example:config` | Programmatic config (LLM / embedding / DBs) |
| [`visualize.ts`](examples/visualize.ts) | `npm run example:visualize` | Render knowledge graph to HTML |
| [`pipeline-engine.ts`](examples/pipeline-engine.ts) | `npm run example:pipeline` | Low-level pipeline API (no credentials needed) |

All examples validate required env vars up front and exit 0 with a clear `SKIP`
message when they are absent, so they can be run in CI without secrets.

## Constructor

```ts
const c = new Cognee(settings?)
```

`settings` is an optional object (or JSON string) that overrides env-derived defaults.
Keys are the canonical Settings field names (`llmModel`, `embeddingProvider`,
`vectorDbProvider`, etc.). Absent keys keep their env-variable or compiled-in default.

## Config

Use `c.config` to change settings after construction. Granular setters are synchronous
and take effect immediately (the engines are lazily rebuilt on the next pipeline call).

```ts
c.config.setLlmModel("gpt-4o");
c.config.setLlmApiKey(process.env.OPENAI_TOKEN!);
c.config.setEmbeddingProvider("openai");
c.config.setEmbeddingModel("text-embedding-3-small");

// Bulk setters (throw on unknown key or type mismatch) — one per subsystem:
c.config.setLlmConfig({ model: "gpt-4o", temperature: 0.2 });
c.config.setEmbeddingConfig({ provider: "openai", model: "text-embedding-3-small" });
c.config.setVectorDbConfig({ provider: "brute-force" });
c.config.setGraphDbConfig({ provider: "kuzu" });

// Generic key-value setter:
c.config.set("llmModel", "gpt-4o-mini");

// Read back the current config (secret fields are redacted):
const cfg = c.config.get();
console.log(cfg);
```

## Pipeline operations

### add

Ingest one or more data items into a named dataset.

```ts
// Text
await c.add({ type: "text", text: "…" }, "my-dataset");

// File
await c.add({ type: "file", path: "/abs/path/to/doc.txt" }, "my-dataset");

// URL
await c.add({ type: "url", url: "https://example.com/article" }, "my-dataset");

// Binary (name is required: it drives MIME detection and names the stored file)
await c.add({ type: "binary", bytes: buffer, name: "report.pdf" }, "my-dataset");

// Multiple items at once
await c.add([
  { type: "text", text: "First document" },
  { type: "file", path: "/abs/path/two.txt" },
], "my-dataset");
```

### cognify

Extract entities and relationships into the knowledge graph.

```ts
await c.cognify("my-dataset");

// With options
await c.cognify("my-dataset", {
  chunkSize: 512,
  summarization: true,
});

// With a custom graph model (its JSON Schema, as an object or a JSON string)
await c.cognify("my-dataset", {
  graphSchema: mySchema,
  chunkAttachment: "all", // "direct" (default) or "all"
});

// Or the same model written in the spec DSL (typed as `GraphSchemaSpec`)
await c.cognify("my-dataset", {
  graphSpec: {
    entities: [
      {
        name: "Person",
        fields: [
          { kind: "relation", name: "worksAt", relation: { targetEntityName: "Company" } },
        ],
      },
      { name: "Company" },
    ],
  },
});
```

An invalid option value is rejected with a `VALIDATION_ERROR`; see
[the custom graph schema guide](../docs/guides/custom-graph-schema.md).

### addAndCognify

Ingest and extract in a single call.

```ts
const { add, cognify } = await c.addAndCognify(
  { type: "text", text: "…" },
  "my-dataset"
);
```

## Search and recall

### search

Query the knowledge graph. Defaults to `HYBRID_COMPLETION`.

```ts
const result = await c.search("What is the capital of France?");

// With options
const result = await c.search("summarise recent events", {
  searchType: "SUMMARIES",
  topK: 5,
  datasets: ["news"],
});
```

All 18 search types are supported (SCREAMING_SNAKE_CASE):
`GRAPH_COMPLETION`, `SUMMARIES`, `CHUNKS`, `RAG_COMPLETION`,
`GRAPH_COMPLETION_DECOMPOSITION`, `GRAPH_SUMMARY_COMPLETION`, `CYPHER`,
`NATURAL_LANGUAGE`, `GRAPH_COMPLETION_COT`, `GRAPH_COMPLETION_CONTEXT_EXTENSION`,
`FEELING_LUCKY`, `FEEDBACK`, `TEMPORAL`, `CODING_RULES`, `CHUNKS_LEXICAL`,
`GRAPH_REPORT`, `HYBRID_COMPLETION`, `CODE`.

### recall

Session-first routing: checks session QA history before falling back to graph search.

```ts
const result = await c.recall("What did we discuss?", {
  sessionId: "session-uuid",
  scope: "auto",   // "graph" | "session" | "session_first" | "session_context" | "trace" | "code" | "all"
                   // ("graph_context" = deprecated "graph"; "code" is never implied by "auto"/"all")
  contextProfile: "qa",   // profile the "session_context" scope renders ("qa" | "agent")
  recordContextUsage: false, // stamp returned guidance as used (own session only); default read-only
  toolsTrigger: "always", // "always" | "on_empty"; validated, no effect until the tools scope exists
});
```

`nodeType`, `nodeName`, `nodeNameFilterOperator` and `verbose` apply to the
graph source as they do to `search`. The `"tools"` scope, an unknown
`toolsTrigger` and node names with an empty `nodeType` fail with a
`ValidationError`.

The `"code"` scope runs one deterministic `CODE` search over the indexed code
graph — `codeQuery`, or `explore` with the query text as seed — and returns
its facts as items with `source: "code"` (a seed the graph cannot resolve
contributes nothing). A `codeQuery` without that scope is a
`ValidationError`, as is a refused operation:

```ts
const result = await c.recall("create_order", {
  scope: ["graph", "code"],
  codeQuery: { operation: "impact_analysis", name: "create_order" },
});
```

`search` and `recall` both take `llmConfig` / `embeddingConfig` to run one
call with its own LLM or embedding model (Python's `llm_config` /
`embedding_config`), keyed by the settings' Python names:

```ts
const result = await c.recall("Who is Alice?", {
  llmConfig: { llm_provider: "openai", llm_model: "gpt-4o", llm_api_key: "sk-..." },
});
```

Each replaces the whole configured section for that call: a setting left out
takes the value the environment (or `.env` file) gave it when the handle was
configured, as Python's settings models read it, else its default; a value set
in code is not inherited. An embedding model whose
dimensions differ from the configured one fails with a `ValidationError`.

## Memory operations

### remember

Composite add + cognify with an optional improvement pass.

```ts
await c.remember({ type: "text", text: "…" }, "my-dataset", {
  selfImprovement: true,   // run improve() after cognify (the default)
  sessionId: "session-id", // session-only mode (no graph writes)
});
```

### improve

Run the four-stage session-graph bridge pipeline.

```ts
const result = await c.improve({
  datasetName: "my-dataset",
  sessionIds: ["session-uuid"],
});
```

Each of `result.stages` (`CogneeImproveStage`) carries `run`: Python's
`StageResult.run` with camelCase keys (`CogneeImproveStageRun`), set when
`feedback_weights`, `persist_session_qa`, `persist_agent_traces` or
`global_context_index` completes on an existing dataset, else `null`.

### rememberEntry

Store a typed memory entry (`"qa"`, `"trace"`, or `"feedback"`) in a session.

```ts
const result = await c.rememberEntry(
  { type: "qa", question: "…", answer: "…" },
  "my-dataset",
  "session-uuid",
  { tenant: "tenant-id" }, // optional
);
```

`opts.datasetId` (a UUID string) targets a dataset by id instead of by name.
The session is bound to the dataset of its first entry: a later entry naming
another dataset, or one the caller may not write, is rejected as a validation
error.

## Datasets

```ts
const datasets   = await c.datasets.list();
const items      = await c.datasets.listData(datasetId);
const hasContent = await c.datasets.has(datasetId);
const statuses   = await c.datasets.status([id1, id2]);

await c.datasets.empty(datasetId);
await c.datasets.deleteData(datasetId, dataId);
await c.datasets.deleteAll();

// Python's reembed_dataset: rebuild a dataset's vectors with the configured
// embedding model (needs ENABLE_BACKEND_ACCESS_CONTROL).
const reembedded = await c.datasets.reembed(datasetId);
```

## Sessions

```ts
const entries = await c.sessions.get("session-uuid", { lastN: 10 });

await c.sessions.addFeedback("session-uuid", "qa-uuid", "Great answer!", 5);
await c.sessions.deleteFeedback("session-uuid", "qa-uuid");
```

## Users

```ts
// Resolve (or lazily create) the default user for this handle.
const user = await c.users.getOrCreateDefault();
```

## Data lifecycle

```ts
// Forget a single item
await c.forget({ kind: "item", dataId: "uuid", dataset: { name: "my-dataset" } });

// Forget an entire dataset
await c.forget({ kind: "dataset", dataset: { name: "my-dataset" } });

// Forget everything
await c.forget({ kind: "all" });

// Replace a data item (delete → re-add → re-cognify)
await c.update("old-data-uuid", { type: "text", text: "updated content" }, "my-dataset");

// Remove all files from storage (metadata DB untouched)
await c.pruneData();

// Wipe graph, vector, metadata, and/or cache backends
await c.pruneSystem({ pruneGraph: true, pruneVector: true });
```

## Cloud: serve / disconnect

`serve` and `disconnect` are module-level functions (not instance methods) because
they operate on global cloud state.

```ts
import { serve, disconnect } from '@cognee/cognee-ts';

// Direct mode (no Auth0 flow; headless-friendly)
const { serviceUrl } = await serve({ url: "http://localhost:8000", apiKey: "key" });
console.log("Connected to", serviceUrl);

// Cloud mode (Auth0 device-code flow — requires a TTY)
await serve();

// Tear down
await disconnect();
await disconnect({ wipeCredentials: true }); // also removes the local credential cache
```

## Visualisation

```ts
// Get the HTML string
const html = await c.visualize();

// Write to a file (returns the absolute path)
const path = await c.visualizeToFile({ destinationPath: "/tmp/graph.html" });
```

Requires the `visualization` feature compiled into the native addon.

## Initialisation and observability

```ts
import {
  init,
  initWithThreads,
  shutdown,
  setupLogging,
  setupTelemetry,
  setTelemetryEnabled,
  isTelemetryEnabled,
} from '@cognee/cognee-ts';

// Boot the Rust tokio runtime (required before any async op).
init();

// Alternatively boot with a fixed worker-thread count.
initWithThreads(4);

// Optional: add file logging. Env (COGNEE_LOG_*, LOG_FILE_NAME, LOG_LEVEL) is
// the default; options win. Process-wide; the first call wins.
setupLogging({ logLevel: "debug", logsRootDirectory: "/var/log/cognee" });

// Optional: enable OTLP trace export. Env (OTEL_*) is the default; options win.
setupTelemetry({ otelExporterOtlpEndpoint: "http://collector:4317" });

// Product analytics are on by default. Turn them off for the whole process
// (wins over TELEMETRY_DISABLED / ENV):
setTelemetryEnabled(false);
isTelemetryEnabled(); // false

// Tear the runtime down (e.g. before process exit).
shutdown();
```

Each handle also exposes `await c.ownerId()`, returning the owner UUID used for
deterministic, per-tenant ID generation.

Set `COGNEE_BINDING_SUPPRESS_LOGS=1` before `require`ing the module to skip the
auto-installed stderr subscriber if your host manages the logging pipeline.

Logging, OTLP export and analytics are process-wide, so a handle's
`config.set(...)` does not reach them — configure them with these functions.
`setupTelemetryAnalytics()` (arm + report) still exists and returns the same
value as `isTelemetryEnabled()`.

## Environment variables

| Variable | Purpose |
|---|---|
| `OPENAI_URL` | LLM API base URL (OpenAI-compatible endpoint). |
| `OPENAI_TOKEN` | LLM API key. |
| `OPENAI_MODEL` | LLM model name (default: `gpt-4o-mini`). |
| `EMBEDDING_PROVIDER` | Embedding provider: `openai`, `ollama`, `onnx`, `mock`. |
| `EMBEDDING_MODEL` | Embedding model name. |
| `EMBEDDING_DIMENSIONS` | Embedding vector dimensions. |
| `EMBEDDING_ENDPOINT` | Embedding API base URL (falls back to `OPENAI_URL`). |
| `EMBEDDING_API_KEY` | Embedding API key (falls back to `OPENAI_TOKEN`). |
| `MOCK_EMBEDDING` | Set `true` to use deterministic SHA-256-derived mock embeddings (no model download); `zero` gives all-zero vectors instead. |
| `COGNEE_BINDING_SUPPRESS_LOGS` | Suppress the auto-installed stderr fmt subscriber. |
| `COGNEE_HOST_SDK` | Suppress binding-armed analytics when the host is an embedding SDK. |
| `TELEMETRY_DISABLED`, `ENV` | Analytics opt-out defaults, read when an event is sent; `setTelemetryEnabled()` wins. |
| `RUST_LOG`, `LOG_LEVEL` | `tracing-subscriber` env-filter level overrides. |
| `COGNEE_LOG_*`, `LOG_FILE_NAME` | Defaults for `setupLogging()`; its options win. |
| `OTEL_EXPORTER_OTLP_ENDPOINT`, `OTEL_SERVICE_NAME`, `OTEL_*` | Defaults for `setupTelemetry()`; its options win. |

---

## Appendix: low-level pipeline API

The original pipeline engine API is available under the `pipeline` namespace:

```ts
import { pipeline, init } from '@cognee/cognee-ts';

init();

const p = new pipeline.Pipeline("my pipeline");
p.addTask(
  pipeline.createAsyncStreamTask(async function* (text) {
    for (const word of (text as string).split(" ")) yield word;
  }),
);
p.addTask(pipeline.createTask((word) => (word as string).toUpperCase()));

const { context } = pipeline.TaskContext.mock();
const results = await p.execute(["hello world"], context); // ["HELLO", "WORLD"]
```

### Task creators

Every callback receives `(input, ctx)` and may return its result directly or
through a Promise. A throw or a rejection fails the task with the error's
message.

| Creator | Async-named alias (C API parity) | Input → output |
|---|---|---|
| `createTask` | `createAsyncTask` | one value → one value |
| `createIterTask` | `createAsyncStreamTask` | one value → many values, fanned out to the next task |
| `createBatchTask` | `createAsyncBatchTask` | up to `batchSize` values → one value |
| `createIterBatchTask` | `createAsyncStreamBatchTask` | up to `batchSize` values → many values |

The aliases are the same functions under the names the C API uses
(`cg_task_async`, `cg_task_async_stream`, …). Stream ("iter") callbacks may
return an array, any iterable (e.g. a generator) or an async iterable (e.g. an
`async function*`); iterables are pulled lazily, one item per downstream
request, so a generator can stream results as it produces them. A batch task
must directly follow a stream task, which is what accumulates its batch.

All symbols previously exported from `@cognee/pipeline` are available at the top
level of `@cognee/cognee-ts` for backward compatibility, and also under `pipeline.*`:

```ts
import {
  Pipeline,
  TaskInfo,
  createTask,
  createIterTask,
  createBatchTask,
  createIterBatchTask,
  createAsyncTask,       // async-named aliases — see "Task creators" above
  createAsyncStreamTask,
  createAsyncBatchTask,
  createAsyncStreamBatchTask,
  CogneeValue,
  TaskContext,
  RunHandle,
  CancellationHandle,
  CancellationToken,
  createCancellationPair,
  ProgressToken,
  Watcher,
  createWatcher,
  createNoopWatcher,
} from '@cognee/cognee-ts';
```

---

## Migration guide

Rename the package and update imports:

```diff
- import { Pipeline } from '@cognee/pipeline';
+ import { pipeline } from '@cognee/cognee-ts';
+ const { Pipeline } = pipeline;
```

Or use the flat re-exports (still supported):

```ts
import { Pipeline } from '@cognee/cognee-ts'; // flat legacy export — unchanged
```

---

## References

- Observability: [docs/observability/opentelemetry.md](../docs/observability/opentelemetry.md), [docs/observability/send_telemetry.md](../docs/observability/send_telemetry.md)
- Python bindings: [python/README.md](../python/README.md)
- C API bindings: [capi/README.md](../capi/README.md)
- cognee-rs workspace: [README.md](../README.md)
- Source: [cognee-rs](https://github.com/topoteretes/cognee-rs)
