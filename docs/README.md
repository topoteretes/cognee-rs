# cognee-rust documentation

Documentation hub. Start here, or jump from the [project README](../README.md).
cognee-rust is a Rust AI-memory pipeline. The primary surface is the **memory
API** — `remember` / `recall` / `improve` / `forget` — which composes the
lower-level pipeline `add → cognify → search`.

API/type detail is rendered from the source by rustdoc — build it with
`cargo doc --no-deps --open`. These pages link to it rather than restating
signatures.

## Start here

| If you want to… | Read |
|---|---|
| Install and run your first commands | [getting-started.md](getting-started.md) |
| Learn the core concepts & terminology | [concepts.md](concepts.md) |
| Understand the project and its parts | [architecture.md](architecture.md) |
| Know what each operation does | [operations.md](operations.md) |
| Follow a focused how-to | [guides/](guides/README.md) |
| Configure it (env vars, settings) | [configuration.md](configuration.md) |
| Pick how to drive it (CLI / bindings / HTTP) | [tools/](tools/README.md) |
| Swap a backend (LLM, vector, graph, …) | [tools/backends.md](tools/backends.md) |
| See what's planned / not yet done | [roadmap/](roadmap/README.md) |

## Main parts

### Getting started & concepts
- **[getting-started.md](getting-started.md)** — install/build, configure an LLM, and your first `remember` / `recall`.
- **[concepts.md](concepts.md)** — the three stores, building blocks (DataPoints, Tasks, Pipelines), and key terminology (Datasets, Sessions, Node Sets, Ontologies, Loaders & Chunkers).
- **[guides/](guides/README.md)** — focused how-tos: custom prompts, custom graph/summary schema, ontology grounding, temporal search.

### Overview & operations
- **[architecture.md](architecture.md)** — workspace layout, crate-by-crate breakdown, design patterns, key dependencies, and the rustdoc guide. (Single source shared with `.claude/CLAUDE.md`.)
- **[operations.md](operations.md)** — the memory API (`remember`/`recall`/`improve`/`forget`) and the lower-level pipeline (`add`/`cognify`/`search`), plus `delete`/`update`/`prune`/`visualize`, and how each maps onto the interfaces.

### Configuration
- **[configuration.md](configuration.md)** — canonical config reference: resolution order, every env var grouped by subsystem, the `ConfigManager` runtime API, and the CLI `config` subcommand. Logging lives here too.

### Tools
- **[tools/cli.md](tools/cli.md)** — the `cognee-cli` binary.
- **[tools/bindings.md](tools/bindings.md)** — Python / C / JavaScript SDKs.
- **[tools/http-server.md](tools/http-server.md)** — note: `cognee-http-server` and its docs are not part of this repository.
- **[tools/backends.md](tools/backends.md)** — pluggable providers.
- **[tools/README.md](tools/README.md)** — index, incl. dev/ops tooling (observability, benchmarking, visualization, release).

### Observability & performance
- **[observability/opentelemetry.md](observability/opentelemetry.md)** — OTLP tracing.
- **[observability/send_telemetry.md](observability/send_telemetry.md)** — opt-out product analytics.
- **[performance/mock-benchmark.md](performance/mock-benchmark.md)** — offline mock-LLM benchmark (+ [rationale](performance/python-approach.md)).
- **[performance/cpu-profiling.md](performance/cpu-profiling.md)** — CPU profiling findings: where the pipeline spends CPU + prioritised optimisations.
- **[performance/chunk-token-overcount.md](performance/chunk-token-overcount.md)** — the per-word chunk token over-count (SDK-632): what was measured, the fix, and how to reproduce it.
- **[performance/memory-retention.md](performance/memory-retention.md)** — measuring cognify's peak-RSS slope (SDK-507): the instrument, the sweep, and the first numbers.

### Build & release
- **[build/prerequisites.md](build/prerequisites.md)** — native build tools (`cmake`, `protoc`, compiler floors), which feature sets need them, and the GCC 13 floor for Ladybug.
- **[build/lbug-rebuilds.md](build/lbug-rebuilds.md)** — Ladybug rebuild troubleshooting.
- **[build/sccache.md](build/sccache.md)** — one sccache cache shared by every worktree of this repo and `cognee-cloud-rs`: setup, measured gains, caveats.
- **Reclaiming disk space** — `bash scripts/clean_all.sh` cleans all four Cargo workspaces (a root `cargo clean` misses the binding workspaces); see [CONTRIBUTING.md § Cleaning build artifacts](../CONTRIBUTING.md#cleaning-build-artifacts).
- **[RELEASE.md](RELEASE.md)** — release runbook.

### Roadmap
- **[roadmap/](roadmap/README.md)** — gaps ([not-implemented](roadmap/not-implemented.md)), open design decisions ([open-questions](roadmap/open-questions.md); the HTTP-server ones are not tracked here), and active implementation plans.

