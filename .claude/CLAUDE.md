# Cognee-Rust Project Guide

## Project Overview

Cognee-Rust is a Rust port of the Python [cognee](https://github.com/topoteretes/cognee) library — an AI memory pipeline that transforms raw data into persistent, queryable knowledge graphs. The goal is both to run on edge devices (Android, embedded) with local models and to serve as a drop-in replacement of the Python `cognee` SDK, while maintaining 90%+ correctness parity.

**Core pipeline:** `add (ingest)` → `cognify (knowledge graph extraction)` → `search (context retrieval)`

## Python Reference Codebase

The Python implementation in the [cognee repository](https://github.com/topoteretes/cognee) (under the `cognee/` directory) serves as the reference for all Rust ports. If you need the Python sources for reference, clone with `git clone --depth 1 https://github.com/topoteretes/cognee.git /tmp/cognee-python`. If the task requires understanding of the Python codebase, read the documentation in that repository (e.g. `/tmp/cognee-python/README.md`, docs, and inline docstrings) before proceeding.

## Workspace structure, crates, patterns & dependencies

The workspace layout, the crate-by-crate breakdown, the cross-cutting
architecture patterns, the key-dependency table, and the rustdoc guide live in
the public docs — single source of truth:

- **[docs/architecture.md](../docs/architecture.md)** — workspace tree, crate
  breakdown, architecture patterns, key dependencies, `cargo doc` guide.
- **[docs/operations.md](../docs/operations.md)** — what `add`/`cognify`/`search` and the lifecycle ops do.
- **[docs/configuration.md](../docs/configuration.md)** — full env-var / `Settings` / `ConfigManager` reference.
- **[docs/tools/](../docs/tools/README.md)** — CLI, bindings, pluggable backends (the HTTP server and its docs are not part of this repository).
- **[docs/README.md](../docs/README.md)** — documentation hub / index.

Keep `docs/architecture.md` updated when crates are added or change — do not
re-introduce a duplicate crate list here.

## Build & Development

```bash
# Format the code
cargo fmt

# Check compilation (all targets including tests and examples)
cargo check --all-targets

# Run clippy
cargo clippy --all-targets

# Run tests (debug mode by default, no --release unless explicitly asked)
cargo test
```

### Keep the edit-build-test loop narrow

Every integration-test target statically links the whole stack (~80-300 MB each), so *which*
tests you build matters more than anything else for iteration time. Most crates therefore
compile their ungated test files as modules of **one aggregated binary**, `tests/it.rs`
(`autotests = false`; layout and rules in
[CONTRIBUTING.md § Integration-test layout](../CONTRIBUTING.md#integration-test-layout)), and
only feature-gated suites, suites CI names with `--test`, and suites that need a process of
their own are separate `[[test]]` targets:

- Unit tests of one crate: `cargo test -p <crate> --lib` (seconds), not `cargo test -p <crate>`
  (also builds and links that crate's integration binaries).
- One integration file of an aggregated crate: `cargo test -p <crate> --test it <file_stem>::`
  (one test: `--test it <file_stem>::<test_name>`). The filter is a **substring** match, so
  `type_delete::` also runs `structural_edge_type_delete::`; check the `running N tests` count,
  or use `cargo nextest run -p <crate> --test it -E 'test(/^<file_stem>::/)'` for an exact
  match. A separate target (it has its own
  `[[test]]` entry in the crate's `Cargo.toml`): `cargo test -p <crate> --test <file_stem>`;
  add `--features …` from that target's `[[test]] required-features` if it has any.
- **Where a new test file goes** (decide in this order; full rationale in CONTRIBUTING.md):
  1. It touches process-global state → its own `[[test]]` with a comment saying why. Under
     `cargo test` every file of `it` / `it_<feature>` shares **one process** (nextest isolates
     each test, so CI will *not* catch a leak — only local `cargo test` does). Process-global
     means: process env (`set_var`, `$HOME`, cwd), a global tracing subscriber or
     `SpanCapture`, a first-call-wins `OnceLock` (LLM pacer / in-flight permits), a
     process-wide registry or admission hook, or `wait_for_background_tasks` / the
     background-task count (it drains *every* file's tasks), or re-exec of its own binary.
  2. A CI step or script names it with `--test <name>`, or `assert_pg_suite_ran.sh` floors
     its test count → its own `[[test]]` (renaming it breaks the lane).
  3. Its whole file is behind `#![cfg(feature = …)]` → never in `it`. Add it to the crate's
     `it_<feature>` group if one exists for exactly that feature set, else create the group
     (`tests/it_<feature>.rs` + `[[test]]` with `required-features`) once two files share the
     set, else its own `[[test]]` with `required-features`.
  4. Otherwise → `mod <file_stem>;` in the crate's `tests/it.rs`. Shared helpers are declared
     once in `it.rs` and imported with `use crate::<helper>;`, never their own `mod`.
  `scripts/check_test_modules.sh` (in `check_all.sh` and CI lint) fails on a file no target
  compiles and on a feature-gated file (file-level `#![cfg]` or `#[cfg]` on its `mod` line)
  reached from a target without `required-features`; it cannot check the features *match*.
- Crates still on cargo's auto-discovery (no `autotests = false`: session, telemetry,
  embedding, chunking, observability, components, migration, logging, truth-subspace, …) build
  every `tests/*.rs` as its own binary automatically. Once such a crate has two or more ungated
  test files, convert it (`autotests = false`, `tests/it.rs`, explicit `[[test]]` entries for
  the rest) rather than adding a third binary. Leave telemetry's `noop_fallback` and the
  chunking wasm targets as they are (see "Feature-gated tests" below).
- Run the whole workspace (`cargo test`, `scripts/check_all.sh`) once at the end, not per edit.
- `cargo check -p <crate>` / `cargo test -p <crate>` resolve dependency features for that
  package alone and can recompile 100+ dependency crates that a workspace build already has;
  prefer `cargo check --workspace --all-targets` for type-checking.
- Need full debug info (a debugger)? `CARGO_PROFILE_DEV_DEBUG=2 cargo …` — the dev profile
  only emits line tables (see root `Cargo.toml`).
- A fresh worktree's first build is mostly dependencies. If the machine has the shared sccache
  set up ([docs/build/sccache.md](../docs/build/sccache.md)), they come from cache (~3x faster
  `cargo check`); `~/.local/lib/sccache-wt/sccache --show-stats` in the worktree shows hits.
  Never export `CARGO_INCREMENTAL=1` — sccache then fails the build.

```bash
# After making changes, run the full check suite:
scripts/check_all.sh
```

### Cargo.lock (committed)

The root, `capi/` and `bindings/` `Cargo.lock` files are committed. Commit the lock changes
your PR causes (a new/removed dependency: a build or `cargo update --workspace` writes them),
and nothing else — **never run a bare `cargo update`** in a feature PR; the weekly
`cargo-update.yml` PR moves versions. `.cargo/config.toml` enforces a 3-day
`min-publish-age` cooldown on every resolve; never weaken it in config, and use the one-shot
override in CONTRIBUTING.md (MSRV section) only when a fix truly cannot wait.
`scripts/check_lockfiles.sh` (in `check_all.sh` and CI) catches a stale lock.

### Cleaning build artifacts (disk space)

The repo has **three** Cargo workspaces (root, `capi/`, `bindings/`), so `cargo clean` at
the root only clears one of them (`bindings/target` alone routinely exceeds 20 GB). Never
hand-roll `rm -rf` over target dirs — use `bash scripts/clean_all.sh` (`--help` lists the
flags, `--dry-run` reports sizes without deleting).

Do not restate the flag/artifact list here or in the READMEs — it drifts. The canonical
prose lives in
[CONTRIBUTING.md § Cleaning build artifacts](../CONTRIBUTING.md#cleaning-build-artifacts)
and the runtime source of truth is the script's own `--help`. When a new Cargo workspace or
generated artifact dir is added, extend `CARGO_MANIFESTS` / `ALL_ARTIFACTS` in the script
(and its header comment, which is what `--help` prints).

**Disk is full** — go down this list and stop once there is enough room (what each mode
removes: CONTRIBUTING.md § Cleaning build artifacts and `--help`):

1. `bash scripts/clean_all.sh --stale` — removes only build output nothing uses; the warm
   cache survives.
2. `git worktree remove .claude/worktrees/<name>` for finished agent worktrees.
3. `cargo clean --manifest-path bindings/Cargo.toml` — usually the largest workspace; the
   root cache survives.
4. `bash scripts/clean_all.sh` — the full clean.

## Test Patterns

- **Async tests:** `#[tokio::test]` for all async test functions (only async runtime used)
- **Mock objects** (behind `testing` feature flag): `MockStorage` (HashMap-based), `MockGraphDB`, `MockVectorDB`. No MockDatabase — tests use real in-memory SQLite (`sqlite::memory:`). All mocks re-exported via `cognee-test-utils`.
- **Temp directories:** `tempfile::tempdir()` for isolated test environments
- **Inline tests:** `#[cfg(test)] mod tests` in source files for focused unit tests
- **Integration tests:** ~300 files under `crates/*/tests/` across 24 crates; 15 crates turn auto-discovery off (`autotests = false`): in 14 of them (cognify, database, llm, lib, search, ingestion, bindings-common, visualization, delete, code-graph, core, vector, ontology, cli) the ungated files are modules of one aggregated `tests/it.rs` binary, and suites sharing one feature set are grouped likewise (`it_sqlite` in database, `it_bedrock` in llm, `it_ladybug` and `it_testing` in graph, `it_testing` in cognify, `it_pipeline_run_registry` in core); graph has only feature groups — see "Keep the edit-build-test loop narrow" above
- **E2E tests:** CLI E2E via `assert_cmd`, integration tests requiring `COGNEE_E2E_EMBED_MODEL_PATH` / `COGNEE_E2E_TOKENIZER_PATH` env vars, cross-SDK tests in `e2e-cross-sdk/`
- **Conditional skipping:** Tests gracefully skip when required env vars or models are unavailable
- **Feature-gated tests:** e.g. `#![cfg(feature = "fs")]` for filesystem-specific session tests. A file-level `#![cfg(feature = ...)]` **also needs a `[[test]]` target with a matching `required-features` entry** in that crate's `Cargo.toml` — without one, a lane that does not enable the feature still builds the target and reports a green `running 0 tests`, indistinguishable from a lane that ran them. Every such target in the repo is wired this way (SDK-666), so **a new feature-gated test file needs its `[[test]]` entry added at the same time**. That target may be a group of files gated on exactly the same features (`tests/it_sqlite.rs` with `required-features = ["sqlite"]`, …), but do **not** declare a feature-gated file as a `mod` of the ungated `tests/it.rs`: `#![cfg(feature = ...)]` on a module silently drops just that module, so `it` stays green with that file's tests missing, and `required-features` cannot be set per module. In crates with `autotests = false`, `scripts/check_test_modules.sh` fails on both mistakes — a file no target compiles, and a file-level feature `cfg` reached by a target without `required-features` — but it cannot check that the declared features *match* the file's `cfg`, and it does not look at crates that keep auto-discovery. The single exception **among feature-gated targets** is `crates/telemetry/tests/noop_fallback.rs`: it is gated on `cfg(not(feature = "telemetry"))`, and `required-features` is a conjunction of features that must be ON, so it cannot be declared and still reports a green zero wherever `telemetry` is enabled. It is covered instead by a dedicated `--no-default-features` lane in both `scripts/check_all.sh` and `ci.yml` — that lane is the only thing that runs it, so do not drop it (its manifest says so at the `[[test]]` group). Three more targets are gated on something other than a feature, so `required-features` — which takes feature names only — cannot express them either, and they stay green zeros on every native lane: `crates/chunking/tests/wasm.rs` and `wasm_browser.rs` (`cfg(target_arch = "wasm32")`), of which only `wasm.rs` is actually executed anywhere in CI (the wasm32 lane runs it under Node; `wasm_browser.rs` is compile-checked there and needs a browser + WebDriver to run, so it is a manual local step); and `crates/database/tests/pipeline_run_attribution.rs` (`cfg(any())`), quarantined pending its T3 re-home, which therefore runs **nowhere** — nothing will notice if it is never restored.
- **Serial tests:** `#[serial_test::serial]` for PostgreSQL tests that cannot run in parallel
- **Test fixtures:** Ontology test files in `crates/ontology/tests/fixtures/`, shared test data modules in cognify and search

## Running Integration & E2E Tests

### Environment variables

Most integration tests require an OpenAI-compatible LLM and locally-downloaded embedding models. Configure via `.env` at the project root or export directly:

| Variable | Required | Default | Purpose |
|---|---|---|---|
| `OPENAI_URL` | Yes | — | OpenAI-compatible API base URL |
| `OPENAI_TOKEN` | Yes | — | API key |
| `OPENAI_MODEL` | No | `gpt-4o-mini` | LLM model name |
| `COGNEE_TEST_MODEL_DIR` | No | `target/models` | Directory for cached embedding models |
| `COGNEE_E2E_EMBED_MODEL_PATH` | No | auto from model dir | Path to BGE-Small-v1.5 ONNX model |
| `COGNEE_E2E_TOKENIZER_PATH` | No | auto from model dir | Path to BGE-Small tokenizer.json |

### Postgres-gated suites

Several suites need a live Postgres and are **silently skipped** without it — a skipped case still prints `ok`, so pass `-- --nocapture` and read the `running N tests` line rather than the exit status. Each is also behind a non-default cargo feature, so omitting `--features` compiles the target down to zero tests and still exits 0.

> **⚠️ Point these at a throwaway server, not a database you care about.** Isolation is *not* uniform. The `TEST_POSTGRES_URL` and `PGGRAPH_TEST_URL` suites, and the two inline `pgvector_adapter.rs` cases, each create their own throwaway database off the server the URL names and drop it again — safe against an existing instance. **The two suites in the first two rows below do not.** They connect straight to the database the URL names, and their `make_adapter()` helper iterates `list_collections()` calling `delete_collection()` on every entry, which issues a real `DROP TABLE` — so running them against a working cognee database destroys every vector collection table in it. The `DB_*`-gated ingestion and `migration_compat` suites likewise operate directly on the named database.

| Variable | Suites | Own DB? | Image | Command |
|---|---|---|---|---|
| `PGVECTOR_TEST_URL` | `crates/vector/tests/pgvector_integration.rs` (24) | **no — drops all collections** | `pgvector/pgvector:pg16` | `cargo test -p cognee-vector --features pgvector,testing --test pgvector_integration -- --nocapture` |
| `DB_PROVIDER=postgres` + `DB_HOST`/`DB_PORT`/`DB_NAME`/`DB_USERNAME`/`DB_PASSWORD` | `pgvector_span_instrumentation.rs` (3), plus `crates/ingestion/tests/{integration_deduplication,tenant_isolation,image_audio_add}.rs` and `crates/database/tests/migration_compat.rs` — **the ingestion/migration ones are still unwired in CI** | **no** | `pgvector/pgvector:pg16` | `cargo test -p cognee-vector --features pgvector,testing --test pgvector_span_instrumentation -- --nocapture` |
| `PGVECTOR_TEST_URL` | `crates/vector/src/pgvector_adapter.rs` inline (2) | yes | `pgvector/pgvector:pg16` | `cargo test -p cognee-vector --features pgvector,testing --lib -- --nocapture` |
| `TEST_POSTGRES_URL` | `crates/lib/tests/pg_shared_db_single_stack.rs` (1), `crates/lib/tests/pg_full_stack_e2e.rs` (1, needs an LLM), `crates/database/tests/provenance_batch.rs` (3 of 4) | yes | `pgvector/pgvector:pg16` | `cargo test -p cognee --test pg_shared_db_single_stack -- --nocapture` |
| `PGGRAPH_TEST_URL` | `crates/graph/tests/pg_graph_integration.rs` (75), `pg_graph_adapter.rs` inline (4) | yes | `postgres:16` | `cargo nextest run -p cognee-graph --features postgres,testing --test pg_graph_integration --success-output immediate` |

```bash
docker run --rm -d --name cognee-pgv-test \
  -e POSTGRES_USER=postgres -e POSTGRES_PASSWORD=postgres -e POSTGRES_DB=cognee_test \
  -p 5459:5432 pgvector/pgvector:pg16
```

`cargo test`, not `cargo nextest`, for the `PGVECTOR_TEST_URL` suites: those 24 cases share one database and coordinate via `#[serial]`, which only serializes within a process. The pggraph suites moved to nextest once every case got its own database.

### Redis-gated tests

`REDIS_TEST_URL` (e.g. `redis://127.0.0.1:6379`, image `redis:7`) gates the two tests that prove `session.ttl_seconds` reaches Redis keys: `cognee-session`'s inline `session_ttl_expires_every_written_key` (`--features redis`) and `cognee-components`' inline `the_redis_session_store_applies_the_session_ttl` (`--no-default-features --features sqlite,session-redis`). It also gates `cognee-session`'s inline `redis_memify_metadata_round_trips_and_merges` (mixed-type `memify_metadata` round trip + key merge), `redis_trace_steps_are_counted_and_read_from_the_tail` (trace count + tail read) and the SDK-2002 trace-key tests `redis_delete_session_erases_trace_keys`, `redis_traces_use_the_python_key_and_migrate_legacy_lists`, `redis_trace_reads_join_legacy_and_python_lists_before_migration` and `redis_prune_flushes_traces_with_the_database`, all run by the same lane command. **⚠️ `redis_prune_flushes_traces_with_the_database` runs `FLUSHDB` on database 15 (14 when the URL already selects 15) of the server `REDIS_TEST_URL` names, wiping every key there — point `REDIS_TEST_URL` at a throwaway Redis, not one holding data you care about.** All skip as `ok` without it; CI runs them in the `redis-session` lane (ci.yml, mirrored in community.yml), guarded by `assert_pg_suite_ran.sh`.

### Running Rust workspace tests

```bash
# Run all tests (downloads embedding models if missing, single-threaded for LLM isolation)
bash scripts/run_tests_with_openai.sh

# Run a specific test by name
bash scripts/run_tests_with_openai.sh test_fact_extraction
```

The script sources `scripts/lib/common.sh` and runs the workspace tests via `cargo nextest run --workspace --no-capture` when `cargo-nextest` is available (plus a separate `cargo test --workspace --doc` for doctests), falling back to `cargo test --workspace -- --nocapture --test-threads=1` otherwise. (Tests now use OpenAI embeddings by default; no local ONNX model is downloaded — tests that still require a local embedding model skip gracefully when it is absent.)

### Cross-SDK E2E tests (Python ↔ Rust)

Located in `e2e-cross-sdk/`. Docker-based harness that verifies parity between Python and Rust CLIs.

```bash
bash e2e-cross-sdk/build-rust-binaries.sh   # Rust CLIs into dist/, built in the harness base image
cd e2e-cross-sdk
docker compose up --build
```

**Architecture:** multi-stage Dockerfile packaging a Python cognee venv and the pytest harness. The Rust `cognee-cli` / `cognee-telemetry-emit` release binaries are **not** compiled by `docker build` — since PR #133 (`4db8bbf3`) they are built on the runner, for rust-cache, and copied in from `cognee-rust/dist/`. They are, however, compiled *inside* the Dockerfile's `rust-build-env` stage (the harness base image `ARG HARNESS_BASE` plus C/C++ build deps, no sources) with the checkout and toolchain bind-mounted, so they link against the harness's own glibc/libstdc++. Build them with `bash e2e-cross-sdk/build-rust-binaries.sh` — locally too; a plain host `cargo build --release` on a host newer than Debian Trixie produces binaries that fail in the image with `GLIBC_2.xx not found`. Tests run in pytest on a tmpfs workspace.

**Test suites:**
- `test_add_parity.py` — deterministic checks (no LLM needed): content hash, data/dataset IDs, file content, deduplication, metadata match between SDKs
- `test_cross_read.py` — schema compatibility: Rust reads Python DB and vice versa; Python adds then Rust cognifies (requires OpenAI)
- `test_cognify_structural.py` — LLM-dependent structural comparison with tolerances: node/edge counts within 50%, node type Jaccard similarity >= 0.3

**Fixture flow:** Python `add` runs first to bootstrap the DB and extract `owner_id`/`tenant_id`, then Rust is configured with the same IDs so UUID5 outputs are comparable.

### Full check suite

```bash
scripts/check_all.sh
```

Runs in order: `cargo fmt --check` → `cargo clippy --all-targets -- -D warnings` (doubles as the compilation check) → config-boundary ratchet (`scripts/check_env_boundary.sh`) → integration-test module check (`scripts/check_test_modules.sh`) → Cargo.lock freshness (`scripts/check_lockfiles.sh`) → C API check (`capi/scripts/check.sh`) → C API Rust unit tests (`capi/scripts/test.sh`, slim features; a `capi-check` step in CI) → Python binding check (`python/scripts/check.sh`) → TS binding check (`ts/scripts/check.sh`) → Java binding check (`java/scripts/check.sh`).

### CI (GitHub Actions)

`ci.yml` runs on push/PR to main: a ~1-min `lint` gate (fmt + the no-compile scripts: env-boundary, test-module, lockfile, layout and feature-tree checks, plus `ci/actionlint.sh` — pinned actionlint + ShellCheck over every workflow's `run:` scripts, also in `check_all.sh`) that every other job `needs`, then `clippy` (clippy + check-only feature canaries) in parallel with the tests rather than gating them (its feature-lane *tests* run in `feature-lanes` and `docs`, which also builds the rustdoc; the workspace `test` run covers the `lancedb` and `telemetry` tests, and `telemetry-lanes` keeps only the `--no-default-features` noop lane and the ORT cache writer), an `msrv` job that skips itself while `rust-toolchain.toml` pins the same version as `rust-version`, tests (with `OPENAI_KEY` secret via `scripts/run_tests_with_openai.sh`), `cargo doc --no-deps`, and the binding checks: `capi-check`, `python-check` (one abi3 build, pytest under 3.9, 3.11 and 3.14) and `bindings-check` (one job for the Neon and JNI cdylibs, both built in the dev profile so the shared `bindings/` engine compiles once). Every cache save is main-only (`save-if:` on rust-cache, else an `actions/cache/save` step gated on `github.ref == 'refs/heads/main'`), and the main working set (≈ 9.2 GB measured before PR #603, ≈ 6.6 GB expected after it) must stay under GitHub's 10 GB per-repo quota, and a lockfile-changing push re-mints most of it (~7.6 GB before, ≈ 6 GB after). `clippy`, `test`, `wasm`, `python-check`, `capi-check`, `bindings-check` and `http-parity` bracket their cargo commands with `ci/cache-sweep.sh mark` / `sweep`, which drops the build units the job did not use before rust-cache saves (`msrv` and `publish-dry-run` are not swept) — see [docs/build/ci-test-parallelism.md § Actions cache budget](../docs/build/ci-test-parallelism.md#actions-cache-budget-why-clippy-sometimes-goes-cold) before adding a cache. Three dedicated Postgres lanes — `pgvector-postgres`, `pg-single-db-postgres` and `pggraph-postgres` — run the service-container suites listed above; each (and the `redis-session` lane, and `capi/scripts/test.sh` — the C API Rust unit tests, a `capi-check` step in ci.yml and a slim `capi-rust-tests` lane in community.yml for fork PRs) ends with `scripts/ci/assert_pg_suite_ran.sh`, which fails the lane if any case skipped or if the target compiled to fewer tests than its floor (the `pgvector-spans` lane it replaced reported green for its whole life while running zero tests). The keyless ones are mirrored in `community.yml` for fork PRs. Every gating job must appear in the `notify` aggregator's `needs:` list **and** its `needs.*.result` expression — a job missing from either runs, but its result is not rolled up into the aggregate the board reports. (Note that `main` currently has **no** required status checks at all: protection is one approving review, with no rulesets. So no workflow mechanically blocks a merge today; the `notify` roll-up is what a human reads.) `http-parity.yml` runs the cross-SDK Rust↔Python parity suite on push/PR to main (it is *not* `workflow_dispatch`-only). Despite the name, it is now the **CLI/DB lane only** — COGX import + roundtrip contracts, telemetry parity, provenance parity, logging parity and the cross-SDK delete family (relational delete on every PR, delete parity after cognify when `OPENAI_KEY` is set), driven through the two CLIs and the databases they produce. The HTTP parity phases left this repo with `cognee-http-server`, along with the websocket, sync, permissions and visualize specialty tests; there is no longer a phase-1/phase-3 split here and no `run_phase3` input. The telemetry-parity, COGX-import, relational-delete and cognify-type-parity steps need no secrets (the type-parity step, `test_cognify_type_parity.py`, points both CLIs at the in-process scripted OpenAI-compatible endpoint `harness/scripted_llm.py`, so its graphs compare exactly); LLM-gated steps use `OPENAI_KEY` and skip cleanly when absent (fork-safe), except that the two delete steps and the type-parity step set `HARNESS_FAIL_ON_SKIP=1` and fail on any skip. `ts-prebuild.yml` builds Neon prebuilt binaries for multiple platforms (publishes the `cognee-ts` npm package).

## Coding Conventions

- **`unwrap()` is forbidden in non-test code.** Use one of two alternatives:
  - `expect("reason why this can never panic at runtime")` — when an invariant guarantees the value is always `Some`/`Ok`. The message must explain *why* it cannot fail (e.g. `expect("chunk_start is set whenever we enter the emit branch")`). Do NOT just restate what failed.
  - Proper error/option propagation (`?`, `map_err`, `ok_or`, `match`, etc.) — when the operation can legitimately fail and the error should surface to the caller.
  - Allowed patterns that do not need changing: `Mutex::lock().unwrap()` and `RwLock::read/write().unwrap()` are acceptable because lock poisoning only occurs if a thread already panicked, and there is no meaningful recovery in that case. Add a `// lock poison is unrecoverable` comment when doing this.
- Use `thiserror` for custom error enums in library crates, `anyhow` in binaries/examples
- **Never read the process environment directly** (`std::env::var`/`var_os`/`set_var`, `dotenv::*`). Every knob is a field on a config struct — `Settings` for instance config; `LoggingConfig` and the observability/telemetry settings for process config — read from env only at its config boundary (`Settings::overlay_from(&dyn EnvSource)`, `LoggingConfig::from_env_source`, …) and settable from code. A setting one component reads (adapter/backend option) is declared **by that component** as a `config_section!` returned from its factory's `config_sections()` (registering the factory registers its keys, so a compiled-out feature has none); a cognee-wide setting is a `Settings` field plus **one row in the key registry `crates/lib/src/config/keys.rs`**. Either way it is bound from env and reachable from `ConfigManager::set`, every binding and `cognee-cli config` — never add a hand-written env read, setter arm or CLI key. Unknown keys warn by default and error under `strict_config`. Components get resolved values via constructors and `BackendBuildContext`. Enforced by `clippy::disallowed_methods` in the root `clippy.toml` (which also bans `cognee_config_core::ProcessEnv::new` outside a declared `config boundary:`) and by `scripts/check_env_boundary.sh`, which counts direct-access call sites per production file against `scripts/env_boundary_baseline.txt`: counts may only go down — **never add a `config-unification: legacy` allow or a new direct read**; after migrating a site run `scripts/check_env_boundary.sh --update`. Tests use `MapEnv` or a file-level `allow`. Checklist: [docs/configuration.md § Adding a setting](../docs/configuration.md#adding-a-setting).
- **External providers must stay registrable — adding a vector / graph / LLM backend MUST never require a change to this repository.** An outside crate implements `VectorDbFactory` / `GraphDbFactory` / `LlmFactory`, calls `ComponentRegistry::register_*`, and selects its backend by provider id in configuration. Three rules bind code here:
  - **Never validate a provider id against a fixed list**, and never branch on "is this one of our ids" to decide what a provider gets. `ComponentRegistry`'s own lookup is the only authority on whether a provider exists; its error already names what is registered. Registering over a built-in id must keep replacing that built-in.
  - **Populate every resolved input for all provider ids.** Anything a provider might need from `BackendBuildContext` — above all the assembled Postgres URLs, `graph_postgres_url` / `vector_postgres_url` — is resolved regardless of which provider is selected, and MUST NOT be gated on a built-in's cargo feature (`pgvector`, `pggraph`, …). An external adapter cannot be made to depend on an unrelated built-in being compiled in. Gating these on built-in ids previously made every external Postgres-backed provider unreachable on every entry point; do not reintroduce it. When a resolution fails, pass `Some(Err(cause))` so the factory can restate the real reason.
  - **Keep factories pure with respect to the context.** All env reading and config assembly happens where config is lowered into a `BackendBuildContext`; a `build()` that reads the environment breaks every caller that hand-builds a context.

  Guide: [docs/guides/external-providers.md](../docs/guides/external-providers.md). Pattern: [docs/architecture.md § Architecture patterns](../docs/architecture.md#architecture-patterns).
- Prefer streaming (`AsyncRead + Unpin + Send`) over loading full content into memory
- Prefer `&str` borrows over `String` in intermediate data structures; use byte offset tracking for zero-copy slicing
- All public traits must be `Send + Sync` for multi-threaded async usage
- Use `Arc<T>` for shared ownership in pipeline structs
- UUID v5 for deterministic IDs (content-addressed), UUID v4 for random IDs
- Content hash always includes `owner_id` for per-tenant isolation
- Follow existing patterns: new crates go in `crates/`, expose public API through `lib.rs`
