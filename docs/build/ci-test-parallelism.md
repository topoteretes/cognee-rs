# CI test parallelism

## TL;DR

The workspace test suite runs **in parallel** under `cargo nextest`. Earlier it
ran fully serially (`cargo nextest run --no-capture`, which forces
`--test-threads=1`), taking ~20 min for the run phase alone. Parallel execution
brings that down to a few minutes with no loss of correctness.

## Why serial was unnecessary

The serial requirement was a holdover from the `cargo test` era. Under
`cargo test`, every test in a binary shares **one process and runs on threads**,
so tests that mutate process-global state race with each other:

- `std::env::set_var` / `remove_var` (125+ call sites across the workspace)
- `once_cell`/`OnceLock` singletons (e.g. the telemetry client)

`cargo nextest` runs **each test in its own process**. That process isolation
makes the above state per-test by construction — the global serialization is
redundant. Empirically, the full suite (2312 tests) passes under aggressive
parallelism (validated at 14-way locally) with zero races, leaks, port
conflicts, or timeouts.

The only shared resource the LLM integration tests touch is the OpenAI API
endpoint. That is safe to hit concurrently: `gpt-4o-mini` tolerates the handful
of concurrent calls a CI runner produces, and the OpenAI adapter retries
HTTP 429/5xx with exponential backoff (`crates/llm/src/adapters/openai.rs`).

## Configuration

- **`.config/nextest.toml`** — `default` and `ci` profiles. Both run in
  parallel with `fail-fast = false` (surface every failure in one run). The
  `ci` profile adds `retries = 1` to absorb genuinely transient external
  flakiness without masking deterministic failures (a real bug fails the retry
  too). Concurrency is left at the nextest default (= CPU cores).
- **`scripts/lib/common.sh`** — `run_cargo_tests` invokes
  `cargo nextest run --workspace` (no `--no-capture`). To debug a single test
  serially with live output, pass `--no-capture` manually or set
  `NEXTEST_NO_CAPTURE=1`.
- **`.github/workflows/ci.yml`** — the `test` job exports `NEXTEST_PROFILE=ci`,
  which nextest reads natively to select the `ci` profile.

## Cross-platform test isolation gotcha (found while enabling parallelism)

The CLI integration tests set `XDG_CONFIG_HOME` to a per-test temp dir so each
test gets an isolated config file. `crates/cli/src/config_store.rs`'s
`config_file_path()` originally resolved the config dir via
`dirs::config_dir()`, which **only honors `XDG_CONFIG_HOME` on Linux**. On macOS
`dirs` returns `~/Library/Application Support` unconditionally, so every test
subprocess collided on one shared `config.json` and raced on the atomic
`config.json[.tmp]` replace (`fs::rename` → `ENOENT`). It also polluted the
developer's real config dir.

CI runs on Linux, so this never affected CI — but it broke local parallel runs
on macOS and is a latent correctness gap. The fix makes `config_file_path()`
honor `XDG_CONFIG_HOME` explicitly on **all** platforms (a no-op on Linux,
where `dirs` already resolves it), restoring identical isolation everywhere.

**Lesson for new tests:** to isolate per-test on-disk state across platforms,
set the relevant env override yourself (`XDG_CONFIG_HOME`, and `HOME` for the
`~/.cognee/logs` fallback) — do not rely on `dirs::*` honoring XDG on macOS.

## Approach E — cassette replay for LLM-bound integration tests

A handful of integration tests hit the live OpenAI API on every CI run (20–60s
each). Beyond their own latency, they saturate the 4-core runner, which inflates
the wall time of hundreds of otherwise-millisecond tests via contention (a 12 ms
test can stretch to >15 s). Approach E moves the **deterministic** ones offline
using the cassette record/replay infra in `crates/llm/src/mock/`.

### How it works

- `crates/{cognify,search}/tests/test_utils.rs` (and an inlined copy in the
  delete test) expose `create_llm_from_env(cassette)`:
  - `COGNEE_TEST_REPLAY=1` → replay from `tests/fixtures/cassettes/<name>.json`
    with `MissPolicy::Error` (a stale/missing entry fails loudly instead of the
    `ReplayLlm` default of silently returning an empty graph). No credentials.
  - `COGNEE_RECORD_LLM=1` → wrap the real adapter and write/merge the cassette.
    Credentials are **required** here: with none available this panics rather
    than skipping, because `record-cassettes.yml` deletes the cassettes before
    running and commits the result, so a skip would commit the deletions as a
    successful recording.
  - neither → the real adapter when credentials are available, otherwise
    `None`, and the caller skips. The helper returns `Option<Arc<dyn Llm>>` for
    exactly this reason: a separate guard is one fifteen tests forgot, which
    made a keyless `cargo test -p cognee-cognify` panic for everyone.
- Embeddings use `create_deterministic_embedding_engine()`
  (`MockEmbeddingEngine::deterministic(384)`, `sha256(text)`-derived) — chosen
  **per test in code**, never via a global `MOCK_EMBEDDING` env var, so the
  real-embedding tests below keep a real engine in the same CI run. Using
  deterministic embeddings in *both* record and replay keeps retrieval (and
  therefore retrieval-augmented LLM prompts) byte-reproducible, so cassette keys
  hit.
- CI sets `COGNEE_TEST_REPLAY=1` on the `test` job; the `mock` feature is enabled
  on each crate's `cognee-llm` dev-dep.

### Converted (offline, deterministic, zero API cost)

`integration_fact_extraction`, `integration_summarization`,
`e2e_triplet_vector_cleanup`, `e2e_delete_preview_accuracy`,
`e2e_shared_entity_graph_delete`, `e2e_lifecycle_loop` (cognify);
`last_accessed_update` (search); `hard_mode_orphan_sweep` (delete).

### The cassette boundary (kept on the real API)

Cassettes capture only the **LLM**, not embeddings. A test is *not* convertible
when its assertions depend on real embeddings:

- **Semantic-retrieval assertions** — e.g. `integration_search_matrix` asserts
  the answer contains "germany"/"netherlands"; `search_after_partial_delete`
  expects a query to match a specific doc. Deterministic vectors don't cluster
  semantically, so these fail (even at record time). Also `integration_embeddings`.
- **Non-deterministic query derivation** — `integration_default_backend` build their search query from `entities[0]`,
  whose order isn't stable; the query (and thus the retrieval-augmented prompt)
  varies between record and replay → cassette miss.
- **HTTP-server e2e** (`test_cognify_blocking`, `test_ontology_cognify_search_e2e`)
  — assert on semantic markers and wire the LLM deep into `ComponentHandles`.

These stay on the real API. A `heavy-real-api` nextest concurrency cap was
trialled to stop them co-saturating the runner but showed **no measurable
effect** (3 vs 4 concurrent on 4 cores is marginal; the tests are largely
network-bound) and was removed.

### Re-recording cassettes

When a prompt, schema, or model changes, replay fails with `MissPolicy::Error`.
Regenerate locally with real credentials:

```bash
COGNEE_RECORD_LLM=1 cargo test -p cognee-cognify --test it <file>:: -- --test-threads=1
```

or trigger the **Record LLM cassettes** workflow
(`.github/workflows/record-cassettes.yml`, `workflow_dispatch`), which records
against the live API (OpenAI `gpt-4.1-mini` via the `OPENAI_KEY` secret, the
model the committed cassettes are recorded with) and commits the refreshed
cassettes back to the branch. Each new cassette must also replay offline
(`COGNEE_TEST_REPLAY=1`) before it is accepted. A target that fails either way
keeps its committed cassette; the ones that recorded are still committed, and
the run ends red.

## Actions cache budget (why Clippy sometimes goes cold)

GitHub allows **10 GB of Actions cache per repo** and evicts least-recently-used
entries past that. Every save is main-only (`save-if:` on rust-cache, else an
`actions/cache/save` step gated on `github.ref == 'refs/heads/main'`;
including the release and prebuild workflows, whose tag- and
PR-scoped saves no later run could restore), so the budget is main's working
set. Measured on main after PR #593 settled (2026-12-17, compressed, as
`actions/cache` stores it; `gh api repos/<owner>/<repo>/actions/caches`), and
the expected size of each entry once `ci/cache-sweep.sh` (PR #603) has run
before its next save:

| Key | Before #603 | After (est.) | Saved by | Restored by |
|---|---|---|---|---|
| `workspace-test-v7` | 3.02 GB | ≈ 1.1 GB | `test` | feature-lanes, docs, Postgres/Redis lanes, community |
| `workspace-lint-v8` (was `-v7`) | 1.40 GB | ≈ 0.8 GB | `clippy` | community `lint` |
| `capi-check-v5` | ~1.08 GB | ≈ 1.05 GB | `capi-check` | itself |
| `bindings-dev-v1` | 0.97 GB | ≈ 0.95 GB | `bindings-check` | itself |
| `http-parity-release-v4` | 0.95 GB | ≈ 0.9 GB | `http-parity.yml` | itself |
| `python-v1` | 0.83 GB | ≈ 0.8 GB | `python-check` (one abi3 build, tested on 3.9/3.11/3.14) | itself |
| `wasm-v2`, `publish-dry-run-v2` | 0.29 + 0.21 GB | ≈ unchanged | their jobs | themselves |
| npm, ios registry, maven, ORT, bindings pkgs | 0.14 + 0.10 + 0.04 + 0.03 + 0.17 GB | unchanged | | |
| **total** | **≈ 9.2 GB** | **≈ 6.6 GB** | | |

(`capi-check-v5` was measured as `capi-check-v4`; the bump only moved its ORT
path.) Before #603 that left **under 1 GB of headroom**, less than any one Rust
entry. A push that changes the lockfile (or any `Cargo.toml`) re-keys every
dependency-hashed rust-cache entry at once — about 7.6 GB of new saves next to
the old ones then, ≈ 6 GB now — so main's own working set evicted itself
(observed on 2026-12-18: the ort rc.15 bump, #600, evicted `workspace-lint-v7`
and `http-parity-release-v4` while the new entries were saved); the same
happens on a rust-cache key bump. There is no longer a ccache entry: lbug 0.23
links a prebuilt engine, so there is no C++ compile to cache (see
[lbug-rebuilds.md § CI and Docker](lbug-rebuilds.md#ci-and-docker)).

Before PR #593 the same set was ≈ 11.3 GB — `capi-check-v3` alone was 4.0 GB, and
`workspace-ts-v2` + `workspace-java-v2` held the bindings engine twice (release
and dev) — so main's own caches evicted each other. These rules keep it down:

* **Prune what cannot be reused.** rust-cache drops a workspace's members
  before saving, but decides membership by path, so for `capi/` and
  `bindings/` it kept all of `crates/*` (full-DWARF in capi: 18 GB of the 26 GB
  tree). A fresh checkout rebuilds every path crate anyway, so those jobs run
  `ci/prune-first-party-artifacts.sh` as their last step.
* **Save only the units the saving job used.** rust-cache keeps every build
  unit of a dependency *package*, whatever its hash. A lockfile change restores
  the previous entry through the restore-key fallback, cargo builds the changed
  units under new hashes beside the old ones, and both are saved; nothing ever
  removed the old ones, so the entries only grew. Measured on PR #603: 9.4 GB
  of the 14 GB `workspace-test-v7` restores (995 of 2,369 unit dirs) were units
  the `test` job never looked at — and none of the restore-only jobs
  (feature-lanes, the Postgres and Redis lanes) used one of them either; `docs`
  used 18 (93 MiB of arrow-* variants, which its config-key golden step no
  longer needs — see *Restore-only jobs reuse the `test` build* below). So the seven jobs
  that save a rust-cache entry from a debug or release tree — `clippy`, `test`,
  `wasm`, `python-check`, `capi-check`, `bindings-check` (ci.yml) and
  `http-parity` (http-parity.yml) — run `ci/cache-sweep.sh mark` right after
  the restore and `ci/cache-sweep.sh sweep` as their last step: mark ages the
  atime of every restored fingerprint file, and sweep deletes each
  `build/<pkg>/<hash>/` unit dir whose fingerprint cargo neither read nor wrote
  in between (cargo reads it for every unit of the build graph, fresh or not).
  It takes 2–20 s, runs only when the job's earlier steps succeeded (a failed
  run that saves through `cache-on-failure` saves the unswept tree), and keeps
  everything in a target dir where atime does not work or no unit looks used.
  `msrv` and `publish-dry-run` are not swept.
* **One target dir per job.** `clippy`'s telemetry and no-default lanes used to
  check into `target/telemetry` and `target/no-default`, and rust-cache saved
  all three trees: each dependency those lanes build with unchanged features
  was cached three times (4.3 GB raw, of which ~2.1 GB is needed). They now
  share `target/`, where a unit with the same features has one hash.
* **One profile per workspace.** `ts/scripts/check.sh` and
  `java/scripts/check.sh` both build dev, so `bindings-check` compiles the
  engine once and the second cdylib only its glue.

A sweep only shrinks an entry the next time the job *saves*, and rust-cache
never saves on an exact key hit: an existing entry keeps its old contents until
the next lockfile change re-keys it (or until it is deleted, which costs one
cold run). `workspace-lint` was bumped to `-v8` for that reason — its layout
changed, and v7 restored into the new layout would have rebuilt the
no-default lanes cold on every run.

How "main-only" is spelled: rust-cache takes `save-if:`; every other cache is
an explicit `actions/cache/restore` + `actions/cache/save` pair whose save step
is gated on `github.ref == 'refs/heads/main'` (the pattern `ios.yml` started).
Never a plain `actions/cache@v4` or a `setup-java` / `setup-node` `cache:`
input: both save from whatever ref the run is on and take no save-if. The
shared ORT entry (`ort-…-cpu-linux-x86_64`, path `target/ort-cache`) has one
writer, the end of `telemetry-lanes`: that job restores no target cache, and
its `cargo check -p ort-sys` step (into a never-restored `target/ort-fill`,
~15 s) runs ort-sys's build script on every run, which on an ORT miss downloads
into the shared dir (a job with a warm target cache never rebuilds ort-sys and
would have nothing to save). `-p ort-sys` names a dependency, so cargo keeps the
workspace's feature resolution for it: the unit hash and the downloaded library
are the workspace build's. It saves only on main, on a miss, after
a successful run, and when `libonnxruntime.a` is really there; every other job
and workflow restores it. The release / prebuild workflows (`capi-release`,
`ts-prebuild`, `java-prebuild`) save their ORT and rust-cache entries only from
a `workflow_dispatch` on main, which tag runs can restore. (On an ORT miss
ort-sys downloads the runtime; `ci/ort/prefetch.sh` can seed it from the cognee
mirror only while `ci/ort/runtime.lock` matches the locked ort-sys version.)
What runs on other refs did write anyway is reclaimed by `cache-cleanup.yml`:
on a branch or tag `delete`, and by a closed-PR sweep on every push to main
plus a daily schedule (it used to fire on `pull_request_target: closed`, which
GitHub stopped starting on this repo in December 2026). `gh workflow run
cache-cleanup.yml -f dry_run=true` lists what a sweep would delete.

The C API unit tests (`capi/scripts/test.sh`, a `capi-check` step) add nothing
to this budget: they build a slim `panic = "unwind"` tree that cannot share
`capi-check`'s `panic = "abort"` artifacts, so CI points it at `$RUNNER_TEMP`,
outside every cached directory, and rebuilds it cold each run. `msrv` saves
`workspace-msrv-v2` (~0.5 GB) only while it is not skipping itself.

It blows past 10 GB during **bursts of rapid pushes**: each change to a
`Cargo.toml` (or the lockfile) shifts the dependency resolution, so
`Swatinem/rust-cache` writes a *new* cache version and keeps the old ones until
they age out (7 days) or are evicted. A dozen pushes in a day can leave 3–5
stale versions of each key (≈ 11 GB), and the LRU eviction then drops whichever
working cache ran longest ago — usually `workspace-lint-v7` (now `-v8`) — so the next Clippy
job (formerly part of Lint; it kept the key) rebuilds cold (observed climbing
3 → 36 min over one afternoon). Caches from other branches count toward the same 10 GB, so this is partly repo-wide.

**If Clippy (or any job) is unexpectedly cold:** check usage and prune stale
duplicate versions (keep the newest per key — that one matches the current dep
state and will be restored):

```bash
gh api repos/<owner>/<repo>/actions/cache/usage
gh api "repos/<owner>/<repo>/actions/caches?per_page=100"   # find stale ids
gh api -X DELETE repos/<owner>/<repo>/actions/caches/<id>   # delete stale ones
```

Avoid "fixing" this by dropping a job's cache save — every cache here is
load-bearing (a cold `capi-check` is ~40 min, a cold `msrv`/`clippy` ~20–36 min).
The accumulation is self-correcting once a churn of Cargo.toml edits settles.

### What E delivered

Removing the live-API dependency from 8 tests makes them deterministic, free,
and network-flake-free (CI flakiness dropped to zero). Its **wall-time** impact
is modest — the run phase moved 452s → ~420s — because the uncassettable
real-API tests still dominate it. The `test` job's larger costs are compilation
and `cargo doc`, addressed by separate workflow restructuring: `cargo doc` and
the feature-variant test lanes run beside `test`, split into `feature-lanes`
(the PDF pure-rust lane), `docs` (`cargo doc` + the config-key golden lane) and
`telemetry-lanes` (originally telemetry / no-default lanes + the
telemetry-feature rustdoc; now the no-default lane and the ORT writer, see
*Restore-only jobs reuse the `test` build*).
They were one `docs-and-extras` job that ran 32–40 min and set the PR wall
clock; the split follows target dirs, so no tree is built twice, and keeps each
job near `test`'s length. None saves a rust-cache entry (the first two restore
`workspace-test-v7` read-only, `telemetry-lanes` builds only in target dirs no
cache holds; its one save is the existing ORT entry, on a main miss), so the
split adds nothing to the 10 GB budget above.

### Restore-only jobs reuse the `test` build

A job that restores `workspace-test-v7` read-only only saves time if its cargo
commands resolve to the same unit hashes the `test` job built. A
`cargo test -p <crate> --features …` step does not: `-p` resolves features for
that package alone, so every dependency whose feature set differs from the
workspace build re-hashes, and for anything reaching arrow / datafusion / lance
that is 10+ minutes of compilation for seconds of tests. On warm main runs
(Dec 2026) this made `feature-lanes` (~16 min; 245 crates for the cognee-vector
lancedb lane alone), `docs` (~12 min; 80 crates for the config-key golden),
`pg-single-db-postgres` (11–13.5 min; ~210 crates) and the cognify step of
`pggraph-postgres` (154 crates) the longest jobs of the run.

So those steps run as `cargo test --workspace --test <target>` (or
`cargo nextest run --workspace --test <target>`): `--test` still selects one
binary as long as the target name is unique in the workspace, and the
resolution matches `cargo nextest run --workspace` unit for unit — measured, the
converted steps compile no third-party crate on top of a warm workspace build.
A feature the workspace build lacks is added package-qualified
(`--features cognee-cognify/pggraph`, `--features cognee/session-fs,…`), which
rebuilds only first-party crates as long as it changes no shared third-party
package's features. The rules that keep this true:

* **Target names stay unique.** `--workspace --test X` selects every target
  named `X` (cognee-cli's golden became `cli_config_key_golden` for this).
* **No `-p` lane for what the workspace already runs.** The cognee-vector
  lancedb lane was dropped: the workspace `test` run executes all its tests
  with `lancedb` on.
* **`lint` checks the two contracts** (`scripts/ci/check_feature_unification.sh`,
  `cargo tree` only, ~2 s): the workspace build enables cognee-vector/lancedb,
  and `--features cognee/session-fs,cognee/session-redis` changes no shared
  third-party package's features. The second check caught redis 0.29 enabling
  `num-bigint/default`, which re-hashed arrow-buffer and the arrow chain; the
  `num-bigint` dev-dependency in `crates/lib/Cargo.toml` pins it.

A crate's *library* tests cannot be selected that way: `--workspace --lib`
runs every crate's unit tests and fails to link cognee-python's PyO3 library
(`test = false` for that reason), and `--exclude cognee-python` re-resolves
features (131 units). The `pgvector-postgres` lane's two `--lib` steps
(cognee-vector, and cognee's `api::reembed::collections` cases) therefore run
`cargo nextest run --workspace -E 'package(<crate>) & kind(lib)[ & test(…)]'`,
which builds every workspace test target — exactly the `test` job's build — and
runs only the selected ones. Measured with third-party units warm and
first-party ones cold (what a restore leaves: rust-cache does not keep workspace
crates), on 16 cores: the two `-p` steps compiled 147 + 176 units in
70 + 327 s; the nextest build compiled the 33 remaining first-party packages
in 81 s, and the lane's later steps reuse it. That needs every case that runs
there to tolerate nextest's per-test processes: neither library uses
`#[serial]`, and their Postgres cases each create a throwaway database.

The telemetry lanes went the same way as the lancedb one. The workspace
resolution enables `telemetry` in every crate that has it, so the `test` job
already ran every test and doctest of `cargo test -p cognee-observability` /
`-p cognee-telemetry --features telemetry` (same counts in both logs), and
`cargo doc --no-deps --features telemetry` rebuilds zero units after the `docs`
job's `cargo doc --no-deps` (same `RUSTDOCFLAGS`). Run cold in `telemetry-lanes`
they took ~2.5 + ~5.5 min of a ~9 min job (Dec 2026 main runs); they were
dropped, and `check_feature_unification.sh` fails if the workspace build
(resolved without dev-dependencies, as `cargo doc` is) stops enabling the
feature in either crate.

Two things the dropped step did that the `test` job does differently, both
deliberate:

- **One process per binary.** `cargo test` ran each telemetry test binary's
  cases in one process; the `test` job runs nextest, which isolates every case,
  so a leak between telemetry tests (process env such as `TELEMETRY_DISABLED`,
  the process-wide telemetry config) is no longer caught in CI. That is the same
  coverage every other crate has in CI — only a local `cargo test` (or
  `scripts/check_all.sh`) catches such a leak, as `.claude/CLAUDE.md` says.
  Re-running them in one process would mean a per-package build again (lib unit
  tests cannot be narrowed to one crate with `--workspace`), which is the cost
  this change removed.
- **`TELEMETRY_DISABLED=1`.** The dropped step set it so nothing could reach the
  live analytics proxy; the `test` job now sets it job-wide for the same reason
  (it also covers the CLI tests, which ran without it before). Tests that need
  telemetry on configure it programmatically, which wins over the variable.

What remains per-package: the PDF pure-rust lane (it needs pdfium *off*, which
no workspace build has; ~2 min), the telemetry noop-fallback lane
(`--no-default-features`, own target dir; ~100 small units, under a minute), the
`pggraph-postgres` lane's `--lib` step (`-p cognee-graph --features
postgres,testing` compiles 147 units in 69 s on the same setup, the
workspace build 72 s — no gain), and the `redis-session` lane (it needs
`redis` features the workspace build lacks, and nothing else in it builds
first-party crates, so the nextest form would compile every first-party test
target where its two `-p` builds compile two small slices; not measured).
