# cognee_py

Python bindings for the [cognee-rs](https://github.com/topoteretes/cognee-rs)
pipeline engine, built with [PyO3](https://pyo3.rs/).

Cognee transforms raw text, files, and URLs into a persistent, queryable knowledge graph
via a three-stage pipeline: **add** (ingest) → **cognify** (extract) → **search** (retrieve).

## Installation

`cognee-py` is **not yet published to PyPI** — build it from this repository
with [maturin](https://www.maturin.rs):

```bash
cd python
maturin develop          # builds the native extension into the active venv
```

> A `pip install cognee-py` step will be documented here once the wheel is
> published.

## Quick start

```python
import asyncio
import json
from cognee_py import Cognee, SearchType

async def main():
    cognee = Cognee()           # optionally pass json.dumps(settings) to override defaults
    await cognee.warm()         # build engines and resolve the default user
    await cognee.add(
        {"type": "text", "text": "Cognee turns data into a knowledge graph."},
        "main_dataset",         # dataset_name is required
    )
    await cognee.cognify("main_dataset")   # dataset_name is required
    result = await cognee.search(
        "What does cognee do?",
        {"search_type": SearchType.GRAPH_COMPLETION},
    )
    print(result)

asyncio.run(main())
```

### Closing the handle

`close()` releases what the handle opened — most visibly the relational
connection pool, which for SQLite means the `-wal`/`-shm` sidecar files next to
the database. It blocks until that is done, so the directory holding them can be
deleted as soon as it returns, and it is idempotent. Operations attempted after
it raise `CogneeRuntimeError` rather than silently reopening the database.

Both context-manager forms close on exit:

```python
with Cognee(settings) as cognee:
    ...

async with Cognee(settings) as cognee:
    await cognee.warm()
```

A handle that is garbage-collected without an explicit `close()` still gives its
resources back, so a forgotten handle does not leak for the life of the process —
but only `close()` is deterministic about *when*.

Set environment variables before running:

```bash
export OPENAI_URL=https://api.openai.com/v1
export OPENAI_TOKEN=sk-...
export MOCK_EMBEDDING=true   # skip ONNX model download for quick tests
```

### Upstream-compatible module-level API

An upstream-compatible API is available via `cognee_py.compat` for
drop-in replacement of the Python `cognee` SDK:

```python
import asyncio
from cognee_py import compat as cognee, SearchType

async def main():
    await cognee.add("Cognee turns data into a knowledge graph.", "main_dataset")
    await cognee.cognify("main_dataset")
    result = await cognee.search("What does cognee do?", SearchType.GRAPH_COMPLETION)
    print(result)

asyncio.run(main())
```

The `compat` module above is the supported drop-in alias. The
`cognee-py` distribution intentionally does **not** install a top-level
`cognee` package, so it never shadows the upstream Python `cognee` package. If
you want `import cognee` to work directly, vendor the shim shipped in the repo
([`python/cognee/`](cognee/)) into your project.

## Examples

Runnable example scripts are in the [`examples/`](examples/) directory. Each
script validates required env vars up front and exits 0 with a clear `SKIP`
message when they are absent, so all examples are safe to run in CI without
credentials.

| Script | Run command | What it covers |
|---|---|---|
| [`add_cognify_search.py`](examples/add_cognify_search.py) | `python examples/add_cognify_search.py` | Core add → cognify → search pipeline |
| [`datasets.py`](examples/datasets.py) | `python examples/datasets.py` | Dataset listing, status, deletion |
| [`sessions.py`](examples/sessions.py) | `python examples/sessions.py` | QA history and feedback |
| [`config.py`](examples/config.py) | `python examples/config.py` | Programmatic config (LLM / embedding / DBs) |
| [`visualize.py`](examples/visualize.py) | `python examples/visualize.py` | Render knowledge graph to HTML |

All examples read LLM credentials from the environment. Set `MOCK_EMBEDDING=true`
to skip the ONNX model download and use mock embeddings (fast, no GPU required):

```bash
export OPENAI_URL=https://api.openai.com/v1
export OPENAI_TOKEN=sk-...
export MOCK_EMBEDDING=true
cd python && python examples/add_cognify_search.py
```

## Configuration

### Programmatic config

Pass a JSON settings string to the `Cognee` constructor to override env-derived
defaults. The overlay order is: compiled-in defaults < env vars < constructor argument.

```python
import json
from cognee_py import Cognee

cognee = Cognee(json.dumps({
    "llm_endpoint": "https://api.openai.com/v1",
    "llm_api_key": "sk-...",
    "llm_model": "gpt-4o-mini",
    "embedding_provider": "openai",
    "embedding_model": "text-embedding-3-small",
    "embedding_dimensions": 1536,
}))
```

Generic key/value setters and config read-back via `cognee.config`:

```python
# Set individual keys (typed value, or explicit string form):
cognee.config.set("llm_model", "gpt-4o")
cognee.config.set_str("llm_api_key", "sk-...")

# Read back the current config (secrets are redacted):
cfg = cognee.config.get()
print(cfg)
```

### Environment variables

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
| `COGNEE_BINDING_SUPPRESS_LOGS` | Suppress the auto-installed `pyo3-log` bridge. |
| `COGNEE_HOST_SDK` | Set by an upstream/host `cognee` SDK to suppress this binding's analytics emission (avoids double-counting). |
| `RUST_LOG`, `LOG_LEVEL` | Standard `tracing-subscriber` env-filter level overrides. |
| `COGNEE_LOG_*`, `LOG_FILE_NAME` | Defaults for `setup_logging()`; its `options` dict wins — see docs/configuration.md (Logging section). |
| `OTEL_EXPORTER_OTLP_ENDPOINT`, `OTEL_EXPORTER_OTLP_HEADERS`, `OTEL_SERVICE_NAME` and other `OTEL_*` vars | Defaults for `setup_telemetry()`; its `options` dict wins. |
| `TELEMETRY_DISABLED`, `ENV` | Analytics opt-out defaults, read when an event is sent; `set_telemetry_enabled()` wins. |

## Operations reference

### Pipeline operations

#### add

Ingest one or more data items into a named dataset.

```python
# Text
await cognee.add({"type": "text", "text": "…"}, "my-dataset")

# File
await cognee.add({"type": "file", "path": "/abs/path/to/doc.txt"}, "my-dataset")

# URL
await cognee.add({"type": "url", "url": "https://example.com/article"}, "my-dataset")

# Multiple items at once
await cognee.add([
    {"type": "text", "text": "First document"},
    {"type": "file", "path": "/abs/path/two.txt"},
], "my-dataset")
```

#### cognify

Extract entities and relationships into the knowledge graph.

```python
await cognee.cognify("my-dataset")

# With a custom graph model: its JSON Schema (a dict or a JSON string)
await cognee.cognify("my-dataset", {"graph_schema": schema, "chunk_attachment": "all"})

# Or the same model in the spec DSL, compiled natively
spec = {"entities": [{"name": "Person"}, {"name": "Company"}]}
await cognee.cognify("my-dataset", {"graph_spec": spec})
schema = graph_spec_to_json_schema(spec)  # from cognee_py; upstream's low_level function
```

The compat API takes upstream's arguments instead:
`compat.cognify(graph_model=MyModel, chunk_attachment="all")`, where `MyModel`
is a Pydantic model class (or its schema as a dict), and
`compat.graph_spec_to_json_schema(spec)` compiles a spec as upstream's
`cognee.low_level` function does. An invalid option value
raises `CogneeValidationError`; see
[the custom graph schema guide](../docs/guides/custom-graph-schema.md).

#### add_and_cognify

Ingest and extract in a single call.

```python
result = await cognee.add_and_cognify(
    {"type": "text", "text": "…"},
    "my-dataset",
)
```

### Search and recall

#### search

Query the knowledge graph. Defaults to `HYBRID_COMPLETION`.

```python
result = await cognee.search("What is the capital of France?")

# With options
result = await cognee.search(
    "summarise recent events",
    {"search_type": SearchType.SUMMARIES, "top_k": 5, "datasets": ["news"]},
)
```

All 18 search types are supported (via `SearchType` enum):
`GRAPH_COMPLETION`, `SUMMARIES`, `CHUNKS`, `RAG_COMPLETION`,
`GRAPH_COMPLETION_DECOMPOSITION`, `GRAPH_SUMMARY_COMPLETION`, `CYPHER`,
`NATURAL_LANGUAGE`, `GRAPH_COMPLETION_COT`, `GRAPH_COMPLETION_CONTEXT_EXTENSION`,
`FEELING_LUCKY`, `FEEDBACK`, `TEMPORAL`, `CODING_RULES`, `CHUNKS_LEXICAL`,
`GRAPH_REPORT`, `HYBRID_COMPLETION`, `CODE`.

#### recall

Session-first routing: checks session QA history before falling back to graph search.

```python
result = await cognee.recall(
    "What did we discuss?",
    {"session_id": "session-uuid", "scope": "auto"},
)
```

A `CODE` search runs one deterministic operation over an indexed code graph:
pass it as `code_query` (without one it runs `explore` with the query text as
seed). In `recall` the same query runs in the opt-in `"code"` scope (never
implied by `"auto"` or `"all"`), whose facts come back as items with
`source == "code"`:

```python
await cognee.search("", {"search_type": "CODE",
                         "code_query": {"operation": "neighbors", "name": "create_order"}})
result = await cognee.recall("create_order", {
    "scope": ["graph", "code"],
    "code_query": {"operation": "impact_analysis", "name": "create_order"},
})
```

### Memory operations

#### remember

Composite add + cognify with an optional improvement pass.

```python
await cognee.remember(
    {"type": "text", "text": "…"},
    "my-dataset",
    {"self_improvement": True},
)
```

#### remember_entry

Store a single typed memory entry (QA pair, execution trace, or feedback record).

```python
# QA entry
await cognee.remember_entry(
    {"type": "qa", "question": "What?", "answer": "This."},
    "my-dataset",
    "session-uuid",
)

# Trace entry
await cognee.remember_entry(
    {
        "type": "trace",
        "originFunction": "search",
        "status": "ok",
        "memoryQuery": "What?",
    },
    "my-dataset",
    "session-uuid",
)

# Feedback entry
await cognee.remember_entry(
    {"type": "feedback", "qaId": "qa-uuid", "feedbackText": "Accurate.", "feedbackScore": 5},
    "my-dataset",
    "session-uuid",
)
```

Entry field names are camelCase (the entry dict is passed through verbatim, so
snake_case keys are not recognised). Supported entry types:

- `qa`: `question`, `answer`, `context`, `feedbackText`, `feedbackScore`,
  `usedGraphElementIds` (all optional except `type`).
- `trace`: `originFunction` (required), `status`, `methodParams`,
  `methodReturnValue`, `memoryQuery`, `memoryContext`,
  `errorMessage`, `generateFeedbackWithLlm`.
- `feedback`: `qaId` (required), `feedbackText`, `feedbackScore`.

Unknown `type` values raise `CogneeValidationError`.
Optional `opts` dict supports a `tenant` key and a `datasetId` (UUID string)
that targets a dataset by id instead of by name. The session is bound to the
dataset of its first entry: a later entry naming another dataset, or one the
caller may not write, raises `CogneeValidationError`.

#### improve

Run the four-stage session-graph bridge pipeline.

```python
result = await cognee.improve({
    "dataset_name": "my-dataset",
    "session_ids": ["session-uuid"],
})
```

The result has camelCase keys (`datasetId`, `stages`, `status`, …) and one
entry per stage (`stage`, `status`, `reason`, `error`, `counts`, `durationMs`,
`run`). `run` is Python's `StageResult.run` with camelCase keys: the memify run
of a completed `feedback_weights`, `persist_session_qa`,
`persist_agent_traces` or `global_context_index` stage on an existing dataset
(`status: "PipelineRunCompleted"`, `pipelineRunId`, `datasetId`,
`datasetName`, `payload`, `dataIngestionInfo`, `dataIds`), else `None`. See
`cognee_py.types.ImproveStageRun` (its nested `runInfo` is an
`ImproveStageRunInfo`).

### Datasets

```python
datasets      = await cognee.datasets.list()
items         = await cognee.datasets.list_data(dataset_id)
has_content   = await cognee.datasets.has(dataset_id)
statuses      = await cognee.datasets.status([id1, id2])

await cognee.datasets.empty(dataset_id)
await cognee.datasets.delete_data(dataset_id, data_id)
await cognee.datasets.delete_all()

# Python's reembed_dataset: rebuild a dataset's vectors with the configured
# embedding model (needs ENABLE_BACKEND_ACCESS_CONTROL).
result = await cognee.datasets.reembed(dataset_id)
```

### Sessions

```python
entries = await cognee.sessions.get("session-uuid", {"last_n": 10})

await cognee.sessions.add_feedback("session-uuid", "qa-uuid", "Great answer!", 5)
await cognee.sessions.delete_feedback("session-uuid", "qa-uuid")
```

### Users

```python
# Get or create the default user account
user = await cognee.get_or_create_default_user()
print(user["id"], user["email"])
```

### Data lifecycle

```python
# Forget a single item
await cognee.forget({"kind": "item", "data_id": "uuid", "dataset": {"name": "my-dataset"}})

# Forget an entire dataset
await cognee.forget({"kind": "dataset", "dataset": {"name": "my-dataset"}})

# Forget everything
await cognee.forget({"kind": "all"})

# Replace a data item: it keeps its id (forget memory → pinned re-add → re-cognify)
await cognee.update("old-data-uuid", {"type": "text", "text": "updated content"}, "my-dataset")

# Remove all files from storage (metadata DB untouched)
await cognee.prune_data()

# Wipe graph, vector, metadata, and/or cache backends
await cognee.prune_system({"prune_graph": True, "prune_vector": True})
```

### Visualisation

```python
# Get the HTML string
html = await cognee.visualize()

# Write to a file (returns the absolute path)
path = await cognee.visualize_to_file({"destination_path": "/tmp/graph.html"})
```

Requires the `visualization` feature compiled into the native extension.

Cloud `serve` / `disconnect` are not part of the OSS `cognee_py` package.

## Initialisation and observability

```python
import cognee_py

# Optional: file logging. Env (COGNEE_LOG_*, LOG_FILE_NAME, LOG_LEVEL) is the
# default; the options dict wins. Process-wide; the first call wins.
cognee_py.setup_logging({"log_level": "debug", "logs_root_directory": "/var/log/cognee"})

# Optional: OTLP trace export. Env (OTEL_*) is the default; options win.
cognee_py.setup_telemetry({"otel_exporter_otlp_endpoint": "http://collector:4317"})

# Product analytics are on by default. Turn them off for the whole process
# (wins over TELEMETRY_DISABLED / ENV):
cognee_py.set_telemetry_enabled(False)
print(cognee_py.is_telemetry_enabled())  # False
```

Logging, OTLP export and analytics are process-wide, so a handle's
`config.set(...)` does not reach them — configure them with these functions.

When `cognee_py` is imported, a minimal default subscriber is installed:
a `pyo3-log` bridge that forwards every Rust `tracing::*` event into Python's
standard `logging` module under the `cognee.*` logger tree. The host's
`logging.basicConfig` / `logging.dictConfig` controls level, format, and handlers.

```python
import logging
logging.basicConfig(level=logging.INFO)
logging.getLogger("cognee").setLevel(logging.DEBUG)

import cognee_py  # Rust spans now flow into Python logging
```

Set `COGNEE_BINDING_SUPPRESS_LOGS=1` **before** importing `cognee_py` to
skip the default subscriber. The host then owns all subscriber setup.

### Analytics defaults

Analytics emission is **ON by default** — Python-SDK parity. Analytics are
armed automatically on import (no explicit `setup_telemetry_analytics()` call
required); `setup_telemetry_analytics()` and `is_telemetry_enabled()` both
return the effective state. The environment is read when an event is sent (so
a `.env` loaded by the first handle counts); `set_telemetry_enabled()`
overrides it in either direction, process-wide.

| Condition | Behaviour |
|---|---|
| No opt-out env set | Enabled. `is_telemetry_enabled()` returns `True`. |
| `TELEMETRY_DISABLED=<non-empty>` | Disabled. Returns `False`. |
| `ENV` is `test` / `dev` | Disabled. Returns `False`. |
| `COGNEE_HOST_SDK=<any non-empty>` | Suppressed (defers to the host SDK). Returns `False`. |
| `set_telemetry_enabled(False)` / `(True)` | Disabled / enabled, whatever the env says (`COGNEE_HOST_SDK` still suppresses). |

**Important — if you run this binding underneath another `cognee` SDK that is
already the canonical sender of `send_telemetry` events:** set
`COGNEE_HOST_SDK=<name>` so this binding defers and you avoid double-counting.

## Error handling

All async ops raise subclasses of `CogneeError`:

| Exception | Meaning |
|---|---|
| `CogneeValidationError` | Invalid input (bad data descriptor, unknown config key, malformed settings JSON). |
| `CogneeComponentError` | Component initialisation failed (DB connection, embedding model load). |
| `CogneeServiceBuildError` | Service warm-up failed (engine could not be constructed). |
| `CogneeUserBootstrapError` | Default user resolution failed during `warm()`. |
| `CogneeRuntimeError` | Pipeline or search runtime failure. |
| `CogneeImproveAbortedError` | `improve()` stopped at its fatal stage; a `CogneeRuntimeError` whose `improve_result` holds the partial result. |
| `CogneeUnsupportedError` | Operation not available for the current backend configuration. |
| `CogneeFeatureNotBuiltError` | Feature was not compiled into this build (e.g. `visualization`). |
| `CogneeUnknownConfigKeyError` | Unknown config key passed to `config.set_*` or constructor. |
| `CogneeConfigTypeMismatchError` | Wrong type for a config value. |
| `CogneeError` | Base class — catch this to handle any cognee error. |

```python
from cognee_py import Cognee, CogneeError, CogneeValidationError

try:
    result = await cognee.search("query", {"search_type": "INVALID_TYPE"})
except CogneeValidationError as e:
    print(f"Bad input: {e}")
except CogneeError as e:
    print(f"Cognee error: {e}")
```

## Advanced: low-level pipeline engine

The original pipeline engine API is available directly from `cognee_py`
for advanced orchestration use-cases that do not need the high-level SDK:

```python
import cognee_py

p = cognee_py.Pipeline("my pipeline")
# add_task accepts a plain callable directly (sync, async, generator, or async
# generator — auto-detected). The callable receives each input value.
p.add_task(lambda val: val, name="echo")

ctx = cognee_py.TaskContext.mock()
# execute() takes plain Python values and returns the last task's outputs.
[result] = await p.execute(["hello"], ctx)
```

All pipeline-engine symbols (`Pipeline`, `TaskContext`, `PipelineRunHandle`,
`CancellationHandle`, `CancellationToken`, `cancellation_pair`, `ProgressToken`,
`Watcher`) are available at the top level of `cognee_py`.

## Troubleshooting

- **`ImportError` on `cognee_py`** — run `maturin develop` (or install from PyPI) first.
- **Embedding model download on first run** — set `MOCK_EMBEDDING=true` to skip it in tests.
- **`OPENAI_URL` / `OPENAI_TOKEN` not set** — all examples exit 0 with a `SKIP` message when these are absent; export them before running.
- **Analytics doubly-sent** — analytics are ON by default; if you run this binding underneath another `cognee` SDK that already emits `send_telemetry`, set `COGNEE_HOST_SDK=<name>` so this binding defers.

## References

- Examples: [examples/](examples/)
- Observability: [docs/observability/opentelemetry.md](../docs/observability/opentelemetry.md), [docs/observability/send_telemetry.md](../docs/observability/send_telemetry.md)
- C API bindings: [capi/README.md](../capi/README.md)
- JS/TS bindings: [ts/README.md](../ts/README.md)
- cognee-rs workspace: [README.md](../README.md)
