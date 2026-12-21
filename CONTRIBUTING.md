# Contributing to cognee-rust

Thanks for contributing! cognee-rust is a Rust port of the Python
[cognee](https://github.com/topoteretes/cognee) AI-memory pipeline, with C, JS, and Python
bindings. The headline goal is **90%+ behavioral parity with Python cognee** — keep that in
mind when changing pipeline output, IDs, schema, or ranking.

## Getting started

```bash
git clone https://github.com/topoteretes/cognee-rs
cd cognee-rs
cargo build
```

The default features compile Ladybug's and AWS-LC's bundled C/C++ trees, so that
build needs a C/C++ compiler, `cmake`, `protoc` and OpenSSL 3 on `PATH`, plus
network access for Ladybug's pinned prebuilt engine (on Linux, GCC ≥ 13 for
Ladybug's `<format>`). `scripts/check_all.sh` checks for them up front. See
[docs/build/prerequisites.md](docs/build/prerequisites.md) for the install
one-liners, which feature sets need what, and the compiler floors.

See [`.claude/CLAUDE.md`](.claude/CLAUDE.md) for an architecture overview and the crate map.

## Branching & PRs

- **Branch off `main`.** Never commit directly to `main`.
- One logical change per branch / PR. Don't batch unrelated work.
- Suggested branch name: `task/<short-slug>` or `<type>/<short-slug>`.
- Open the PR against `main`; ensure CI (`ci.yml`) is green before requesting review.

## Commit messages

We use **[Conventional Commits](https://www.conventionalcommits.org/)** with an optional
scope:

```
<type>(<optional scope>): <imperative summary>

<optional body, wrapped at ~72 cols, explaining the *why*>
```

- **Types:** `feat`, `fix`, `docs`, `refactor`, `test`, `chore`, `perf`, `ci`, `build`.
- **Scope** is usually a crate/binding (e.g. `python`, `cognify`, `capi`, `js`).
- Examples from this repo:
  - `fix(python): disable Rust test harness for the PyO3 extension module`
  - `feat(search): add triplet-completion retriever`
  - `docs: add release runbook`
- **AI-assisted commits** must include a co-author trailer, e.g.:
  ```
  Co-Authored-By: Claude Opus 4.8 (1M context) <noreply@anthropic.com>
  ```

## Coding conventions

- Run `cargo fmt` before committing.
- **`unwrap()` is forbidden in non-test code.** Use `expect("why it cannot fail")` with a
  reason, or propagate the error (`?` / `map_err` / `ok_or`). `Mutex/RwLock` lock guards may
  `.unwrap()` with a `// lock poison is unrecoverable` comment.
- Use `thiserror` for library error enums, `anyhow` in binaries/examples.
- Prefer `Arc<dyn Trait>` abstractions; keep public traits `Send + Sync`.
- **Never read the process environment directly.** Add a field to a config struct, read
  its env var at the config boundary, and pass the value down; clippy rejects
  `std::env::var` & co. elsewhere. Checklist:
  [docs/configuration.md § Adding a setting](docs/configuration.md#adding-a-setting).
- **Parity is sacred:** do not change on-disk DB columns, content-hash inputs, UUID5
  namespaces/inputs, vector collection name formats, or stored-file naming unless the change
  is explicitly intended and called out — these stay byte-compatible with Python cognee.

## Testing

Before pushing, run the full gate:

```bash
scripts/check_all.sh
# fmt --check → clippy --all-targets -D warnings (also the compile check) → C/Python/JS/Java binding checks
```

For tests that exercise the LLM / embedding path (cognify, search, fact extraction), use:

```bash
# Downloads BGE-Small embedding models if missing; runs single-threaded for LLM isolation.
bash scripts/run_tests_with_openai.sh                 # full workspace
bash scripts/run_tests_with_openai.sh <test_name>     # a single test
```

These need an OpenAI-compatible endpoint. Configure via `.env` at the repo root:
`OPENAI_URL`, `OPENAI_TOKEN`, and optionally `OPENAI_MODEL`
(see the "Running Integration & E2E Tests" section in `.claude/CLAUDE.md`).

Plain unit tests that don't touch the LLM run with `cargo test`.

### Integration-test layout

Every integration-test target links the whole stack statically, so each one costs
80–300 MB of disk and its own link step. Most crates therefore compile their
integration tests as **one aggregated binary per crate**: `tests/it.rs` declares each
file under `tests/` as a module (`mod remember_tests;`), and the crate's `Cargo.toml`
sets `autotests = false` and declares `[[test]] name = "it"`. The files themselves
stay where they are — only the target they compile into changed.

- **Run one file:** `cargo test -p <crate> --test it <file>::` (the file name is the
  module path prefix of every test in it); one test: `--test it <file>::<test_name>`.
  libtest filters by **substring**, so `type_delete::` also selects
  `structural_edge_type_delete::` — read the `running N tests` line, or use
  `cargo nextest run -p <crate> --test it -E 'test(/^<file>::/)'` for an exact match.
- **Add a test file:** create it under `tests/` and add `mod <file>;` to the crate's
  `tests/it.rs`. Shared helpers (`test_utils.rs`, `common/`) are declared once in
  `it.rs` and imported by the files that use them with `use crate::test_utils;` —
  not with their own `mod test_utils;`, which inside a module would look for
  `tests/<file>/test_utils.rs`.
- **`scripts/check_test_modules.sh`** (run by `scripts/check_all.sh` and CI lint) fails
  if a file under `tests/` (or a `tests/<dir>/mod.rs`) is compiled by no test target.
  With auto-discovery off, a file nobody declares would otherwise never build and its
  tests would never run, silently. It also fails if a feature-gated file — a file-level
  `#![cfg(feature = ...)]`, or `#[cfg(feature = ...)]` on its `mod` line — is compiled by a
  target without `required-features`. It cannot check that the features *match*.
- **Tests now share a process under `cargo test`.** Two files' tests run in parallel
  threads of one process (nextest still gives each test its own process). Anything
  process-global — the process environment, `set_global_default`, a first-call-wins
  `OnceLock`, a process-wide registry or background-task counter (`wait_for_background_tasks`
  drains every file's tasks, which is why `cognee`'s `improve_e2e` is separate), `SpanCapture`
  (it collects every test's spans) — must not leak
  between tests. A file that genuinely needs the process to itself gets its own
  `[[test]]` entry instead of a `mod` line, with a comment saying why.

Some targets stay separate binaries:

- **feature-gated suites** — a file behind `#![cfg(feature = "...")]` is compiled by a
  target with `required-features`, so a lane without the feature omits the target rather
  than building it into a green `running 0 tests`. Never declare one in `it`. Suites gated
  on exactly the same feature set that can share a process may be grouped the same way
  (`tests/it_sqlite.rs` with `required-features = ["sqlite"]`, `it_bedrock`, `it_ladybug`,
  `it_testing`, `it_pipeline_run_registry`): group as soon as two files share the exact
  set; otherwise the file has a `[[test]]` of its own;
- **suites a CI step or script names with `--test <name>`** (the Postgres/Redis lanes,
  whose `scripts/ci/assert_pg_suite_ran.sh` floors count one binary's tests, the
  wasm lane, `cli_e2e`, `failure_parity_probe`, …);
- **suites that need a process of their own** (they mutate `$HOME`, install a
  process-global LLM semaphore, assert on a process-wide counter, …).

Crates not yet converted (session, telemetry, embedding, chunking, observability, components,
migration, logging, truth-subspace) keep cargo's default auto-discovery, so a new file there is
built as its own binary automatically. Convert such a crate once it has two or more ungated
test files, rather than adding another binary; telemetry's `noop_fallback`
(`cfg(not(feature))`) and chunking's wasm32-only targets stay as they are.

### MSRV & lockfiles

The MSRV is **1.100.1**, declared via `rust-version` and pinned for local builds by
`rust-toolchain.toml`. It must be stated in **every** workspace, because the three of
them resolve independently: `[workspace.package]` in `Cargo.toml` and `capi/Cargo.toml`,
and the `[package]` sections of `ts/cognee-ts-neon/Cargo.toml` and
`java/cognee-java-jni/Cargo.toml` (the two members of the `bindings/` workspace, which
declares no `[workspace.package]` of its own). Keep them equal — see the resolution note
below.

(The hard floor from dependencies is lower: on x86_64 the embedded qdrant `quantization`
crate uses AVX-512 intrinsics stabilized in Rust 1.89, and edition 2024 + resolver 3 would
allow 1.85 in principle. The aarch64 build never compiles the AVX-512 path, so a Mac may
build on an older toolchain while CI on x86_64 will not. 1.100.1 is the declared floor
regardless, and the `msrv` CI lane builds against it.)

No workflow hard-codes either version: the `msrv` lane reads `rust-version` from the root
`Cargo.toml`, and `ios.yml` installs its iOS targets on the `channel` it reads from
`rust-toolchain.toml` (every other lane uses that pin as well). Bumping the MSRV or the
pin therefore needs no workflow edit — only the manifests and `rust-toolchain.toml`.

The three workspaces' `Cargo.lock` files (root, `capi/`, `bindings/`) **are committed**, so
every clone, worktree and CI run builds the same graph. Version bumps arrive in one weekly PR
opened by `.github/workflows/cargo-update.yml`. In a feature PR, change the lock only for what
the PR adds or removes: a build or `cargo update --workspace` does that, and bare
`cargo update` (which moves everything) does not belong there. `scripts/check_lockfiles.sh`
(in `check_all.sh` and CI lint) fails when a lock no longer matches its manifests.
Consumers of the published crates resolve their own graph; the lock does not reach them.

`.cargo/config.toml` sets `registry.global-min-publish-age = "3 days"`, a supply-chain
cooldown: any resolve in this repo (`cargo update`, `cargo add`, a new dependency) only picks
versions published at least three days ago, so a malicious release has time to be caught and
yanked first. When an urgent fix needs a newer release, prefix that one command with
`CARGO_RESOLVER_INCOMPATIBLE_PUBLISH_AGE=allow`, for example
`CARGO_RESOLVER_INCOMPATIBLE_PUBLISH_AGE=allow cargo update -p <crate>`.

On any resolve, the edition-2024 MSRV-aware resolver (`resolver = "3"`) picks dependency
versions compatible with the declared `rust-version`.

That last point is why the declarations have to agree. The resolver caps each workspace
at versions its own `rust-version` allows, so a workspace declaring a lower MSRV resolves an
older graph. While `capi`/`ts` said 1.89 and root/`java` said 1.91, the two groups picked
`cc 1.2.65` and `cc 1.4.0` respectively — and 175 of 836 external crates differed in version
between them. `cc` sits in lbug's build-dependency closure, so that split alone forced a
second full build of the bundled Ladybug C++ tree
(see [docs/build/lbug-rebuilds.md](docs/build/lbug-rebuilds.md)).

If `scripts/check_all.sh` fails with an error like
`roaring@x.y.z requires rustc 1.101.0` (or any other "requires rustc > 1.100.1"), you have a
**stale local lockfile** that pinned a version published with a higher MSRV — it is not a
real breakage (a fresh resolve under the pinned toolchain selects a 1.100.1-compatible version).
Recover by regenerating the lock or pinning the offending crate down, e.g.:

```bash
# Regenerate fresh (uses the 1.100.1-aware resolver), or pin the specific crate:
cargo update                                            # whole workspace
cargo update -p roaring@0.11.4 --precise 0.11.3         # one transitive dep
# capi/ and bindings/ are their own workspaces — run the same from inside
# whichever one drifted (bindings/ covers both cdylibs at once).
```

## Shared compile cache (optional)

Fresh worktrees, fresh clones and the first build after `clean_all.sh` recompile every
dependency. With sccache and the wrapper in `scripts/sccache-wrapper/`, all checkouts of this
repo and of `cognee-cloud-rs` share one cache, and a fresh worktree's
`cargo check --workspace --all-targets` drops from ~4 min to ~80 s. Setup, numbers and
caveats: [docs/build/sccache.md](docs/build/sccache.md).

## Cleaning build artifacts

This repo contains **three** Cargo workspaces, so a plain `cargo clean` at the root leaves
most of the disk usage behind (the bindings `target/` alone routinely exceeds 20 GB). Use:

```bash
bash scripts/clean_all.sh                   # cargo clean all 3 workspaces
bash scripts/clean_all.sh --all             # ...plus non-Cargo build outputs
bash scripts/clean_all.sh --dry-run --all   # report sizes, delete nothing
bash scripts/clean_all.sh --stale --dry-run # only what no current build uses
bash scripts/clean_all.sh --help            # authoritative flag/artifact list
```

`--stale` is the gentle option: instead of `cargo clean` it removes only build output that
no current build can use, so the next build stays warm. That is output of older
toolchains (the flat `deps/` + `.fingerprint/` layout of pre-1.100 cargo, such as the 1.91
toolchain this repo pinned before, and
fingerprints or incremental caches written by another rustc), build units no build has
used for 14 days (`--stale-days N`), and the `target/` dirs of Claude agent worktrees that
are no longer registered or whose branch is merged. Recent use is read from atime, because
a no-op cargo build changes no mtimes, so the age category is skipped on `noatime`
mounts and off Linux. A build that holds its cargo lock right now is never touched. The
`--help` header explains how each category is detected and why it is safe.

| Workspace | Target dir | Cleaned by root `cargo clean`? |
|---|---|---|
| `Cargo.toml` (root — `crates/`, `examples/`, `python/`) | `target/` | yes |
| `capi/Cargo.toml` (separate workspace, decision D10) | `capi/target/` | **no** |
| `bindings/Cargo.toml` (`ts/cognee-ts-neon` + `java/cognee-java-jni`) | `bindings/target/` | **no** |

`--all` adds the generated non-Cargo outputs (npm, tsc, the Neon `.node` binaries, Maven,
`capi/build*`, `ios/.build`, wheels, `__pycache__`); run `--dry-run --all` for the exact
list with sizes rather than trusting a copy of it here. Two things are deliberately **not**
in `--all`, because nothing in `scripts/check_all.sh` or the per-binding check scripts
brings them back:

- **`target/models`** — downloaded ONNX/tokenizer files: the test harness's model cache
  (`COGNEE_TEST_MODEL_DIR`), the SDK's pre-`cache_root_directory` default
  `EMBEDDING_MODEL_PATH`, and the source `scripts/android-build-and-deploy.sh` stages models
  from. (The SDK default is now `<cache_root_directory>/models`, `./.cognee_cache/models`,
  which this script never touches.) It is preserved
  across the root `cargo clean` (stashed and restored); pass `--include-models` to drop it.
- **`capi/CogneeSDK.xcframework`** — ~6.6 GB, 20–30 min to rebuild via
  `capi/scripts/build_xcframework.sh`, and `ios/Package.swift` cannot resolve without it.
  Pass `--xcframework` to drop it.

Local databases and data stores (`cognee.db`, `.data_storage/`, `.cognee_system/`) are never
removed — they can hold a developer's own knowledge graph.

For Docker, `--docker` removes **only the images this repo builds** — today just the
~5 GB `cognee-e2e-cross-sdk` image from the `e2e-cross-sdk/` harness. It is not part of
`--all` because rebuilding it recompiles both SDKs from scratch, and it is a no-op when
docker is absent or the daemon is down.

Everything else Docker holds is left alone on purpose. A dev machine typically also carries
unrelated images (kind node images, other services' `:local` tags) and a BuildKit cache
shared across every project, so `clean_all.sh` prints the daemon-wide reclaimable total for
information and never runs `docker system prune` itself. Two details worth knowing if you
extend `DOCKER_IMAGES`: removal is by `repo:tag` rather than image ID, because several tags
routinely share one ID and `docker rmi <id>` would delete all of them; and the freed total
counts each image once no matter how many tags point at it.

### C API example linking

`capi/scripts/check.sh` builds 19 C example/smoke binaries. They link
`libcognee_capi.dylib` — which the same `cargo build` already produces alongside
the `.a` — rather than the static archive. Linking the archive embeds the whole
bundled Ladybug engine into every binary (lbug marks its 17 C++ archives
`+whole-archive`), which is 264 MB each and a 4.9 GiB `capi/build` tree; against
the dylib they are ~50 KB each.

`example_sync_task` stays statically linked on purpose, so `capi/build` is
~267 MB rather than ~17 MB — that one binary is nearly all of it. It is the
canary for the `.a` link path and for the hand-maintained Apple-framework list
in `capi/CMakeLists.txt`; a missing entry there is what broke the build in
\#116, and nothing else would catch it now.

**Do not add `-Wl,-dead_strip` to it.** That would take it to ~16 MB and is
tempting for exactly that reason, but ld64 dead-strips before it checks for
undefined symbols, so the flag silently discards the missing-framework errors
the canary exists to raise — verified both ways on the real link line. Pass
`-DCOGNEE_CAPI_STATIC_EXAMPLES=ON` to link everything statically again.

### Which profile settings drive the size

Debug info is the dominant term, and it reaches further than the Rust artifacts: cargo derives
the `OPT_LEVEL`/`DEBUG` env vars it passes to build scripts from the profile, and the `cmake`
crate maps those onto the `CMAKE_BUILD_TYPE` used for lbug's bundled Ladybug C++ tree. Setting
`opt-level >= 1` **and** `debug = 0` together takes that tree from 2.9 GiB to 213 MiB; either
one alone does nothing for it (`debug = "line-tables-only"` counts as "wants debug info").
The `bindings/` workspace sets the pair in `[profile.dev]` — a debug build of
`ts/cognee-ts-neon` went from 12.1 GiB to 3.3 GiB. See
[docs/build/lbug-rebuilds.md](docs/build/lbug-rebuilds.md) for the full table.

The root workspace's own crates build with `debug = "line-tables-only"` in `[profile.dev]`
(dependencies are already at `debug = 0`): backtraces keep `file:line`, test binaries are
half the size, and relinking after an edit is ~3x faster (measurements in the root
`Cargo.toml`). Use `CARGO_PROFILE_DEV_DEBUG=2 cargo build` when you do need full debug info
for a debugger — it reuses the same target dir and only rebuilds the workspace crates.

## Language bindings

Each binding has its own check script (also invoked by `scripts/check_all.sh`):

| Binding | Source | Check | Notes |
|---|---|---|---|
| **C API** (`capi/`) | separate Cargo workspace | `bash capi/scripts/check.sh` (CMake build + C examples/smokes); `bash capi/scripts/test.sh` (the crate's Rust unit tests, slim build — a step of CI job `capi-check`) | FFI must never panic across the boundary — sanitize/propagate, never `unwrap()` caller data. Headers + built lib are the artifact. |
| **JavaScript/TypeScript** (`ts/`) | Neon (`ts/cognee-ts-neon/`, member of the `bindings/` workspace) | `bash ts/scripts/check.sh` | Return JS errors instead of panicking into the V8 runtime. |
| **Python** (`python/`) | PyO3 (`cognee-python`, workspace member) | `bash python/scripts/check.sh` | Exercised by pytest (the Rust test harness is disabled for the extension module — it has no libpython at link time). |

When you change core crate behavior, check whether the bindings expose it and update them
(and their tests) to keep the SDK surfaces in sync.

## Cross-SDK parity

Parity with Python cognee is verified by the `e2e-cross-sdk/` Docker harness:

```bash
bash e2e-cross-sdk/build-rust-binaries.sh   # Rust CLIs, built in the harness base image
cd e2e-cross-sdk && docker compose up --build
```

If your change could affect IDs, schema, chunking, prompts, or vector collections, run it.

## License

By contributing you agree your contributions are dual-licensed under the project's
**MIT OR Apache-2.0** license (see [`LICENSE-MIT`](LICENSE-MIT) and
[`LICENSE-APACHE`](LICENSE-APACHE)).
