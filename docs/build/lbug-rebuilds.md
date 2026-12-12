# Why lbug's C++ thirdparty keeps rebuilding (and the ccache setup that fixes it)

Investigated 2026-06-12 against `lbug` 0.14.1, which always compiled from
source. Since the move to 0.23.0 the default build links a pinned prebuilt
instead (see *Which engine gets linked* below), so this applies only to source
builds through the crate (Android, or `LBUG_BUILD_FROM_SOURCE`). The
temporary LadybugDB-commit engine (SDK-1694 F5) is built outside cargo, once
per machine, by `scripts/build-lbug-engine.sh`. The `lbug` crate (Ladybug graph DB) bundles the entire Ladybug C++ source tree and compiles it with CMake from its
`build.rs` into cargo's `OUT_DIR`. One full build is ~2 minutes of C++
compilation (1,008 compiler invocations) and a ~2.6 GB `out/` directory
(17 static libraries: lbug itself plus utf8proc, antlr4, re2, parquet, thrift,
snappy, zstd, mbedtls, brotli, lz4, roaring_bitmap, simsimd, …).

## Root cause

Cargo names the build directory `target/debug/build/lbug-<unit-hash>` and the
unit hash includes the fingerprints of the **build-dependency closure** of the
crate — for lbug that is `cmake`, `cc`, `cxx-build`, `rustversion` and their
transitive deps. Empirically verified:

- Changing a **lib** dependency of lbug in `Cargo.lock` (e.g. `rust_decimal`
  1.41 → 1.40) does **not** change the hash; the existing OUT_DIR is reused.
- Changing a **build** dependency (e.g. `cc` 1.2.60 → 1.2.59) **does** change
  the hash. Cargo creates a brand-new, empty OUT_DIR and `build.rs` runs the
  whole CMake build from scratch. The old 2.6 GB directory is left behind.

`cc` releases several times a month, so any lockfile re-resolution — a fresh
checkout/worktree (no lockfile is committed; this repo ships as an SDK), or
dependency churn like the June 2026 `cookie`/`time = "=0.3.46"` saga (`time`
is also a direct lbug dependency) — silently bumps the closure and forces a
full rebuild. The main checkout accumulated 4 complete lbug builds in a month
(~10 GB of stale artifacts); each Claude agent worktree builds its own copy.

The hash is **path-independent**: a worktree with an identical `Cargo.lock`
and toolchain computes exactly the same `lbug-<hash>`. Only the lockfile and
toolchain matter.

### Where lbug gets built

| Context | Target dir |
|---|---|
| Main workspace | `target/` |
| Each Claude agent worktree | `.claude/worktrees/*/target` |
| `bindings` workspace (Neon + JNI cdylibs) | `bindings/target` |
| `capi` workspace (default-features check) | `capi/target` |
| e2e Docker harness | inside the image |

(`target/check-noop` from `check_all.sh` and the capi slim check don't build
lbug — `cognee-telemetry` and the `sqlite,testing` feature set don't pull it.)

## The fix: ccache on the bundled CMake builds (wired into the repo)

CMake (≥ 3.17) initializes `CMAKE_<LANG>_COMPILER_LAUNCHER` from the
environment at first configure, and the `cmake` crate inherits the cargo
process environment. The repo's `.cargo/config.toml` `[env]` section points
those variables at `scripts/ccache-launcher.sh`, which uses ccache when
installed and is a transparent pass-through otherwise — machines without
ccache build exactly as before.

Two non-obvious settings are required (also in `[env]`):

- `CCACHE_NOHASHDIR=true` — these are `-g` builds; by default ccache hashes
  the compile cwd (it ends up in debug info as `DW_AT_comp_dir`), and the cwd
  is exactly the per-unit-hash OUT_DIR that keeps shifting. Without this,
  every entry misses (measured: 6/1008 hits).
- `CCACHE_BASEDIR=<checkout root>` — lbug's own `src/` compilations pass
  `-I<OUT_DIR>/build/src/include` for generated headers; basedir rewrites
  those to cwd-relative paths so they match across OUT_DIRs and worktrees.

Measured on Apple Silicon (cargo build -p lbug, debug profile), simulating
the churn by pinning `cc` to successive versions so cargo picks a fresh
OUT_DIR each time:

| Scenario | Wall time | ccache hits |
|---|---|---|
| Cold cache, fresh OUT_DIR | 1m 52s | 0 / 1008 |
| Warm cache, fresh OUT_DIR | **15.6s** | 1000 / 1008 (99.2%) |

The residual 15s is CMake configure + archiving/linking the static libs,
which ccache cannot cache.

### Per-machine setup

```bash
brew install ccache          # macOS; apt/dnf install ccache on Linux
ccache --max-size 20G        # optional headroom; one lbug tree is ~0.3 GiB compressed
```

Nothing else — the committed launcher + `[env]` config picks it up
automatically, including in worktrees (each worktree carries the config) and
in the `bindings`/`capi` workspaces (cargo walks up to the root config). To bypass
per-shell: `CMAKE_CXX_COMPILER_LAUNCHER="" cargo build …` (a set env var wins
over `[env]`).

Caveat: the launcher is a POSIX `sh` script; on Windows set the
`CMAKE_*_COMPILER_LAUNCHER` env vars to `ccache` directly or to empty.

## The cargo profile decides how big the C++ tree is (2.9 GiB vs 213 MiB)

Investigated 2026-07-31, separately from the rebuild-frequency problem above:
the *size* of each `out/` tree is set by the cargo profile of whatever is
being built, and the mapping is not the obvious one.

Cargo hands every build script an `OPT_LEVEL` and a `DEBUG` env var derived
from the profile of the package it belongs to. The `cmake` crate turns that
pair into a `CMAKE_BUILD_TYPE`, so lbug's Ladybug tree inherits the Rust
profile:

| `opt-level` | `debug` | CMake build type | `out/` size |
|---|---|---|---|
| 0 | any | `Debug` | 2.9 GiB |
| ≥ 1 | non-zero (incl. `"line-tables-only"`) | `RelWithDebInfo` | 2.6 GiB |
| ≥ 1 | `0` | `Release` | **213 MiB** |

Two consequences that are easy to get wrong:

- **`debug = "line-tables-only"` does nothing for the C++ side.** Any non-zero
  debug level reads as "wants debug info", so the tree stays at 2.6 GiB. It is
  a good setting for the Rust half and irrelevant to this one.
- **`opt-level = 1` alone does nothing either** — at `debug = 2` (the dev
  default) it only moves Debug to RelWithDebInfo, 2.9 → 2.6 GiB.

Only `opt-level >= 1` **and** `debug = 0` together reach a plain Release C++
build. The `bindings/` workspace (the Neon + JNI cdylibs) sets exactly that pair
in its `[profile.dev]` for this reason, and `bindings/Cargo.toml` carries the
measurement table; it is the difference between a 12.1 GiB and a 3.3 GiB debug
`target/`.

### Escaping the trade-off: pin lbug, not the whole graph

Wanting debug info for Rust dependencies while *not* paying for it in the
vendored C++ is a normal thing to want, and the two are separable — the rule
above keys off lbug's own profile, so overriding that one package is enough:

```toml
[profile.release.package."*"]
debug = "line-tables-only"   # every Rust dependency keeps line tables

[profile.release.package.lbug]
debug = 0                    # …except lbug, whose build script builds the C++
```

Measured in `capi` (release, aarch64-apple-darwin, from clean):

| Third-party `debug` | lbug `out/` | `capi/target` | `libcognee_capi.a` |
|---|---:|---:|---:|
| `0` | 213 MiB | 4.7 GiB | 0.78 GiB |
| `"line-tables-only"`, lbug included | 2.6 GiB | 16.2 GiB | 3.12 GiB |
| `"line-tables-only"`, lbug pinned to `0` | 213 MiB | 10.5 GiB | 2.02 GiB |

The pin costs only the line tables of lbug's own Rust binding layer — generated
FFI glue nobody steps through — and saves 5.7 GiB of `target/` plus 1.1 GiB of
static library. `capi/Cargo.toml` ships this configuration.

Measured from clean on aarch64-apple-darwin, one workspace at a time. The
per-workspace totals that follow from it:

| Workspace | Profile | `target/` |
|---|---|---|
| `capi` | release, `debug = true` | 21.7 GiB |
| root | dev, `--all-targets` | 19.9 GiB |
| `bindings`, Neon only | dev, cargo defaults | 12.1 GiB |
| `bindings`, Neon only | dev, opt-level 1 + debug 0 | 3.3 GiB |
| `bindings`, both cdylibs | dev, opt-level 1 + debug 0 | 3.9 GiB |
| `bindings`, either cdylib | release | 2.8 GiB |

The "both cdylibs" row is the one the shared workspace buys: adding the second
cdylib to a dev tree that already holds the first costs 0.54 GiB and 7 crates
rather than a second 3.3 GiB engine build. It only applies when both are built
in the *same* profile — `ts/scripts/check.sh` builds release and
`java/scripts/check.sh` builds dev, so a `check_all.sh` run gets no sharing.

## Complementary measures

### Keep resolutions stable (no committed lockfile)

This repo intentionally does not commit `Cargo.lock` (SDK). To reduce churn
frequency anyway:

- Don't run bare `cargo update`; bump specific crates with
  `cargo update -p <crate>`.
- If churn becomes painful again, lbug's volatile build-dep closure can be
  stabilized with exact pins in `[workspace.dependencies]` the same way
  `time = "=0.3.46"` is pinned today (e.g. `cc = "=1.2.60"` declared as a
  build-dependency of `cognee-graph`). Trade-off: exact pins propagate to
  SDK consumers if/when crates are published, so prefer ccache.

### Reclaim disk

Only the newest `lbug-<hash>` matches the current lock; stale siblings are
~2.6 GB each:

```bash
ls -dt target/debug/build/lbug-*/out | tail -n +2 | xargs rm -rf
```

Stale agent worktrees each hold a 13–18 GB target dir; remove with
`git worktree remove <path>`.

### CI and Docker (both wired)

- GitHub Actions (`ci.yml`): every job runs `hendrikmuhs/ccache-action`,
  which installs ccache (the committed launcher picks it up automatically)
  and persists the cache via actions/cache. Only the `lint` job — the root
  of the job DAG — saves; the five downstream jobs restore-only, so each run
  pushes one ccache blob instead of six near-identical ones into the 10 GB
  repo cache quota. This matters more in CI than locally: no lockfile is
  committed, so a `cc`/`cmake` release on crates.io invalidates the Swatinem
  target caches of **all** jobs at once, and GitHub runners have only 4
  vCPUs for the from-scratch C++ build. ccache keys on
  compiler + flags + source content (not cargo's unit hash), so the
  capi/bindings workspaces' independent resolutions hit the same entries.
  `CCACHE_COMPILERCHECK=content` is set workflow-wide because runner-image
  updates touch `/usr/bin/cc` mtimes, which would invalidate the default
  mtime-based compiler check.
- e2e Docker harness (`e2e-cross-sdk/Dockerfile` + `http-parity.yml`): no
  ccache. The image no longer compiles Rust (#133); the binaries are built by
  `e2e-cross-sdk/build-rust-binaries.sh` in the Dockerfile's `rust-build-env`
  stage with the checkout bind-mounted, so lbug's C++ objects live in the
  host target dir, which `http-parity.yml` persists with rust-cache. (The
  earlier rust-builder stage with a ccache BuildKit mount and
  buildkit-cache-dance is gone.)
- Rust-side equivalent: `sccache` as `RUSTC_WRAPPER` also caches the ~700
  dependency crates across fresh worktree target dirs. Now wired — see
  "sccache for the Rust half" below for how it stays safe on machines that do
  not have it, and for the two ways of wiring it that are *not* safe.

### sccache for the Rust half (wired, opt-in by installation)

`scripts/check_all.sh` exports `RUSTC_WRAPPER=sccache` when that binary is on
PATH, and leaves it unset otherwise. A caller-set `RUSTC_WRAPPER` still wins.

Deliberately *not* done two more obvious ways, both of which are broken in ways
that only surface off a macOS dev machine:

- **A `#!/bin/sh` wrapper script**, mirroring `ccache-launcher.sh`. A shell
  interposed between cargo and rustc drops every environment variable whose
  name is not a valid shell identifier. Linux `/bin/sh` is dash, which discards
  `CARGO_BIN_EXE_cognee-cli`, so `crates/cli/tests` fails to compile;
  `env CARGO_BIN_EXE_cognee-cli=X dash wrapper.sh env | grep -c cognee-cli`
  prints 0 under dash and 1 under bash. This was tried and turned PR CI red on
  every Linux runner while passing locally.
- **`build.rustc-wrapper` in `.cargo/config.toml`.** That applies on Windows
  too, where CreateProcess cannot launch a `.sh` at all, breaking every Windows
  release leg — the same hazard `capi-release.yml` already resets the CMake
  launcher variables for.

Toggling sccache does **not** invalidate cargo fingerprints: verified by
building, rebuilding with a wrapper, then rebuilding without — both follow-ups
were 0-crate no-ops. So installing or removing it costs no rebuild.

The trade against the config.toml approach is scope: this covers
`check_all.sh` runs rather than every `cargo` invocation. Export it yourself
for interactive builds.

What it will not cache, by design rather than by failure: units built with
`-C incremental` (every first-party crate), proc macros, build scripts, and
the final bin/cdylib/staticlib links. Those fall back to a normal compile. The
registry dependencies are the cached part — the same graph this repo compiles
three times over (root, capi, bindings; the two cdylibs in bindings share one
build only when both use the same profile).

### Escape hatch: prebuilt Ladybug (`LBUG_LIBRARY_DIR`)

`lbug`'s `build.rs` skips the bundled CMake build entirely when
`LBUG_LIBRARY_DIR` + `LBUG_INCLUDE_DIR` are set. All 17 static archives must
be collected into that single lib dir (harvest from one successful
`out/build` tree: `src/liblbug.a` + `third_party/*/lib*.a`). Removes the C++
build from every context permanently, but must be redone on each lbug version
bump; with ccache in place it should not be needed.

## Which engine gets linked

> **Temporary (SDK-1694 F5): a LadybugDB `main` commit, built from source.**
> No Ladybug release contains the fixes for stores lbug 0.14 wrote yet
> ([LadybugDB/ladybug#1743](https://github.com/LadybugDB/ladybug/pull/1743),
> [#1744](https://github.com/LadybugDB/ladybug/pull/1744)), so the engine is
> commit `e076487472c8024df9d3ea4f4d5fb4cbf18f9c6c` of
> [LadybugDB/ladybug](https://github.com/LadybugDB/ladybug) `main`, built by
> `scripts/build-lbug-engine.sh`. See
> [Linking a Ladybug main commit](#linking-a-ladybug-main-commit); the release
> prebuilt described next comes back with the swap listed there.

From 0.17 on, the `lbug` crate's `build.rs` does not compile its bundled C++
by default: it runs `scripts/download_lbug.sh`, which fetches a prebuilt static
`liblbug` from the LadybugDB GitHub releases. With `LBUG_VERSION` unset it asks
for the **latest** release, so the crate version in `Cargo.toml` does not
decide which engine you link, and the result changes whenever upstream tags a
release. While triaging SDK-1128, tests that claimed 0.19.0 fixed a bug had in
fact linked the latest prebuilt, v0.21.2.

With a release pinned, `.cargo/config.toml` sets `LBUG_VERSION` (`force =
false`) to the same version as `lbug = "=<version>"`. Keep the two in step.
`lbug`'s `build.rs` checks, in order: `LBUG_LIBRARY_DIR` + `LBUG_INCLUDE_DIR`
(link that directory, build nothing), then the prebuilt download (skipped with
`LBUG_BUILD_FROM_SOURCE`), then a CMake build of the bundled source (or of
`LBUG_SOURCE_DIR`).

**Why the prebuilt and not a source build (`LBUG_BUILD_FROM_SOURCE`).** Both
archives bundle zstd and lz4. Upstream's release archive is one combined
object with those symbols made local; a source build through the crate's
`build.rs` exports them (`ZSTD_compressBound`, `LZ4_compress_default`, …),
and any binary that also links LanceDB's `zstd-sys` / `lz4-sys` fails to link
on Linux with `rust-lld: duplicate symbol`. The versions differ (Ladybug's
zstd 1.5.7 vs `zstd-sys`'s 1.6.0), so `--allow-multiple-definition` would
silently mix two zstd builds and is not an option. lbug's
`LBUG_LOCALIZE_BUNDLED_SYMBOLS` only post-processes a *downloaded* archive,
and the crate's CMake call does not pass Ladybug's own
`LBUG_LOCALIZE_STATIC_SYMBOLS` option. 0.14.1 had none of this because it
compiled zstd inside a C++ namespace (`lbug_zstd::`).

What the prebuilt costs:

- **Network and `curl` at build time**, from
  `github.com/LadybugDB/ladybug/releases`, with no checksum. If the download
  fails for any reason (no network, no `curl` in a build container), lbug
  *silently* falls back to a source build, and the failure only surfaces at
  link time as `duplicate symbol: ZSTD_*`. That error means "the prebuilt was
  not fetched", not a code problem. Point `LBUG_PREBUILT_CACHE_DIR` at a persistent directory to
  reuse it across builds.
- **The archive is chosen by the build host's `uname`, not the Rust target.**
  Cross builds (`cross` for Linux arm64) need the target's archive fetched
  explicitly and passed in through `LBUG_LIBRARY_DIR` + `LBUG_INCLUDE_DIR`.
- **No Android or iOS archives exist.** Those targets build from source
  (`LBUG_BUILD_FROM_SOURCE=1`, which `scripts/android-build-and-deploy.sh`
  sets). That is supported, but only safe in a binary that does not also link
  `zstd-sys`/`lz4-sys` (`android-default` drops LanceDB). The source build
  needs an OpenSSL 3 built for the target: point `OPENSSL_ROOT_DIR` at its
  prefix (the NDK ships none), and ship its `libssl.so`/`libcrypto.so` next to
  the binary.
- The macOS arm64 archive is built with `minos 13.3`.

The ccache setup above only matters for source builds now.

### Linking a Ladybug main commit

(SDK-1694 F5, temporary.) While a fix cognee needs is on LadybugDB `main` but
in no release, the engine is that commit built from source, and the
`lbug` crate stays the crates.io binding of the last release.

**The pin, in one place:** `.cargo/config.toml`,

```toml
LBUG_LIBRARY_DIR = { value = ".lbug-engine/<commit>/lib", relative = true, force = false }
LBUG_INCLUDE_DIR = { value = ".lbug-engine/<commit>/include", relative = true, force = false }
```

with `<commit>` the full 40-hex LadybugDB commit (today
`e076487472c8024df9d3ea4f4d5fb4cbf18f9c6c`: `main` after #1743, #1744 and
#1722, the storage-version-54 change). Everything else reads the commit from
that path: `scripts/build-lbug-engine.sh`, the CI action
`.github/actions/lbug-engine`, `e2e-cross-sdk/build-rust-binaries.sh`, and
the test `the_linked_engine_is_the_pinned_one`
(`crates/graph/tests/ladybug_store_version.rs`), which fails when the test
binary linked anything else, or when the engine directory's `.complete` stamp
(written by the build script) names another commit. The `lbug` crate is still
`lbug = "=0.23.0"` from crates.io. Its `.cargo_vcs_info.json` names
ladybug-rust commit `17e2fa2a`, the `tools/rust_api` submodule commit of the
pinned Ladybug commit, but marks it `"dirty": true` (published with local
changes), so it matches that commit only approximately. What makes the
binding agree with the engine is the build: its C++ bridge compiles against
the pinned engine's `lbug.hpp`, so an API mismatch fails to compile. (A git dependency on ladybug-rust would not
help: that repository has no engine source, and its `build.rs` then downloads
`main` or a release tarball, unpinned.)

**Building it:** `scripts/build-lbug-engine.sh` (no arguments in this repo)
fetches that one commit, configures it as upstream's release workflow builds
its static archive (`precompiled-bin-workflow.yml`: Release, no shell, the
single-file header, and on Linux `LBUG_LOCALIZE_STATIC_SYMBOLS=TRUE`), and
installs `liblbug.a`, `lbug.hpp` and `lbug.h` into
`${XDG_CACHE_HOME:-~/.cache}/cognee/lbug-engine/<commit>` (override with
`COGNEE_LBUG_ENGINE_CACHE`), then links `.lbug-engine/<commit>` (gitignored)
to it. It runs once per machine and commit (about 15 minutes on 16 cores, a
51 MiB archive); after that it only re-creates the link, so every worktree
and both other workspaces (`capi/`, `bindings/`, which inherit the root
config) share one build. Concurrent runs for one commit take a per-commit
`flock` on `<cache>/.lock-<commit>`: the second waits and then finds the
engine built (without `flock(1)`, as on stock macOS, each run builds in a
work directory of its own and the first to finish installs). `scripts/check_all.sh` runs it first. Without it,
`lbug`'s `build.rs` fails to compile its bridge with `lbug.hpp: No such file
or directory`.

Needs: git, cmake ≥ 3.15, a C++20 compiler (GCC 13+), Python 3.9+, OpenSSL 3
headers, and ninja if available. Linux and macOS only.

**The duplicate zstd/lz4 symbols.** `LBUG_LOCALIZE_STATIC_SYMBOLS` makes every
symbol of the archive local except the Ladybug API (`lbug::`, `lbug_*`), as in
upstream's release archive, so it links next to LanceDB's `zstd-sys` /
`lz4-sys`; the script fails if `ZSTD_compressBound` or
`LZ4_compress_default` is still global. This is also why the crate's own
`LBUG_BUILD_FROM_SOURCE` path is not used (see above). On macOS the option
does not exist (ELF only); `ld64` keeps the first copy of a duplicate symbol
instead of failing, as with upstream's macOS archive.

**Where it is not wired:**

- **Android** (`scripts/android-build-and-deploy.sh`) refuses to start:
  `LBUG_LIBRARY_DIR` wins over `LBUG_BUILD_FROM_SOURCE` in `lbug`'s
  `build.rs`, so it would link the host's engine.
- **Windows**, and the release workflows that cross-build or build per
  platform (`capi-release.yml`, `ts-prebuild.yml`, `java-prebuild.yml`): not
  wired. They run on tags, on dispatch, or for changes to their own files.
- **CI:** every `ci.yml` / `community.yml` job that builds Ladybug runs
  `.github/actions/lbug-engine`, which restores the engine from
  `actions/cache` (key `lbug-engine-v1-<os>-<arch>-<commit>`) or builds it.
  `lint`, which every other `ci.yml` job needs, builds it first on a cold
  cache, so a first run is slower by that build. `http-parity.yml` builds it
  in the harness base image (`build-rust-binaries.sh`) with its own cache.

**Swapping back to a release** (once one contains the fixes):

1. `.cargo/config.toml`: delete the `LBUG_LIBRARY_DIR` and `LBUG_INCLUDE_DIR`
   lines and restore `LBUG_VERSION = { value = "<release>", force = false }`.
2. `Cargo.toml`: `lbug = "=<release>"`.
3. Delete `scripts/build-lbug-engine.sh`, `.github/actions/lbug-engine`, the
   steps that call them (`ci.yml`, `community.yml`, `http-parity.yml`,
   `check_all.sh`, `build-rust-binaries.sh`), the Android guard, and the
   `.lbug-engine` line in `.gitignore`.
4. Check `LBUG_STORAGE_VERSION` and the store tests against the release.
5. In cognee-cloud-rs: the same two config lines, `scripts/check_lbug_version.sh`
   and its CI steps, then re-pin the submodule.

`the_linked_engine_is_the_pinned_one` then checks the release prebuilt
instead.

**Storage version.** The pin is exact because the engine is also the on-disk
storage version. The pinned engine writes storage version **54**
([LadybugDB/ladybug#1722](https://github.com/LadybugDB/ladybug/pull/1722));
lbug 0.23 wrote 53. The two SDKs can open each other's stores only while they
agree on it. Bump the engine together with Python cognee's `ladybug` pin (and
its `ladybug_version_mapping`), never alone.

**The upgrade is one-way.** The engine opens every version from 40 to 54 and
rewrites an older store's header to 54 at its first checkpoint, and lbug
checkpoints at a clean close, so opening and closing a store once is enough.
From then on:

- cognee builds that link lbug 0.23 (every cognee-rs build before this
  change) and Python cognee on ladybug 0.23 can no longer open it: they fail
  with "Trying to read a database file with a different version", which
  cognee reports as a store "written by a newer Ladybug".
- There is no downgrade path in Ladybug or cognee. To keep the option of going
  back, copy the store and every `<graph>.*` sidecar while nothing has it
  open, before the first run of the new build.
- A store shared with Python cognee (the same `graph.file_path`) must wait
  until Python ships a ladybug release that writes 54.

Measured with `crates/graph/tests/ladybug_store_version.rs`: a store lbug
0.23.0 wrote through the adapter's schema (`lbug-0.23.0-cognee.lbug`, nodes
and an edge) opens, keeps its data, takes new writes, and is version 54 after
the close.

Stores written by lbug 0.14 are a special case; see
[Stores written by lbug 0.14](#stores-written-by-lbug-014).

**Toolchain and runtime.** lbug 0.23 and the pinned engine need a C++ standard
library with `<format>`: libstdc++ 13 (GCC 13+) on Linux. That holds for the
prebuilt too, because the crate's own C++ bridge includes `lbug.hpp`, which
includes `<format>`; GCC 11/12 hosts (Ubuntu 22.04, Amazon Linux 2023) cannot
build the `ladybug` feature. Unlike 0.14.1 the engine also links OpenSSL 3
(`libssl`, `libcrypto`) dynamically, and `libatomic` on Linux. A source build
additionally needs OpenSSL 3 headers and a Python 3 interpreter.

## Stores written by lbug 0.14

(SDK-1694 O12, F5.) lbug 0.12–0.16 all stamp storage version 40, but only
0.15 and later write the `graphs` catalog set: lbug 0.14.1's
`Catalog::serialize` ends at `internalFunctions`. 0.15+ also write a
header-format byte, `HEADER_FORMAT_VERSION_WITH_DATAFILE_NUM_PAGES = 2`,
right after the database id at offset 44 (magic 4, storage version 8, catalog
and metadata page ranges 4 + 4 each, database id 16); 0.14.1's
`DatabaseHeader::serialize` ends at the database id, and 0.14 does not zero
the rest of its pages, so the byte there is whatever the page held, usually 0
(`cognee_graph::read_store_header_format`, `cognee_graph::is_lbug_014_store`).

**With the pinned engine, a store lbug 0.12–0.14 wrote opens and is upgraded
in place.** Upstream
[#1743](https://github.com/LadybugDB/ladybug/pull/1743) (with the commits of
[#1742](https://github.com/LadybugDB/ladybug/pull/1742)) reads the `graphs`
set of a version-40 store only when its header carries the format byte, and
bounds every length the deserializers read by the bytes that are left, so a
bad length is an exception instead of an allocation without bound;
[#1744](https://github.com/LadybugDB/ladybug/pull/1744) zeroes the pages the
engine writes. A 0.14 store then reads exactly the catalog 0.14 wrote,
whatever stale bytes follow it, and its header is rewritten to version 54
(with the format byte) at the first checkpoint, after which earlier engines
cannot open it. The adapter runs that checkpoint as soon as it opens any
version-40 store, before anything is written, so the store is current from
its first open (see *Pending lbug 0.12–0.17 WAL* below for what an interrupted one
leaves).

Measured (`ladybug_store_version.rs`): both 0.14.1 fixtures, the stale-tail
one lbug 0.23 failed on with `std::bad_alloc` included, and each with a junk
byte 44 other than 0x02, open, hold the adapter's two tables and no graph
(exactly what the 0.15.3 store gives after the same upgrade), and reopen as
version 54. On the clean fixture with 1,500 random catalog tails, all 1,500
opened with no graph.

**Pending lbug 0.12–0.17 WAL: refused before opening.** The engine does not
replay a WAL that lbug 0.12–0.17 wrote. The WAL header names no writer or
format version, so the engine reads the records, those records do not read
(lbug 0.18 put a `u64` length before every record, upstream commit
[`21b4ad5cd`](https://github.com/LadybugDB/ladybug/commit/21b4ad5cd), "Store
WAL record lengths"), and the replay drops them without an error (also with `throwOnWalReplayFailure` at its
default): the store opens without those commits, the `.wal` is deleted, and
the store is upgraded to version 54. A WAL is left behind only when the
writing process did not close the store: killed, crashed, or an Android app
stopped in the background. Measured with stores the `real_ladybug==0.14.1`
wheel wrote through the adapter's schema, then a `SIGKILL`:

| Store | lbug 0.14.1 reopens it with | The pinned engine opens it with |
|---|---|---|
| 300 nodes / 299 edges checkpointed, 50 / 49 more committed | 350 / 348 | 300 / 299, `.wal` gone, version 54 |
| schema plus 40 / 39, never checkpointed (4 KiB file, all in the WAL) | 40 / 39 | 0 / 0 |
| the same kill, written by ladybug 0.23.0 (version 53) or 0.21.2 (47) | — | 350 / 348 (replayed) |
| the same kill, written by ladybug 0.16.1 (version 40 with the marker) | — | WAL dropped the same way (lbug 0.23.0 drops it too) |

So `LadybugAdapter::new` refuses a storage-version-40 store (with or
without the marker), or a version-41 one (lbug 0.17.x, the last release
before record lengths), next to a `<graph>.wal` or `<graph>.wal.checkpoint`
in the 0.12–0.17 format, before the engine sees it, and leaves every file
untouched. If another process holds that store's file lock, the WAL is live
rather than left behind, and the error says the store is in use instead. The WAL's first record decides. After the header (the 16-byte
database id, the checksum flag and, with checksums on, the header's 8-byte
checksum), a 0.18+ WAL continues with a little-endian `u64` record length
below 2^32 and then the record type, `BEGIN_TRANSACTION` (1) or `CHECKPOINT`
(254). A checksummed 0.12–0.17 WAL continues with the type byte and its
checksum, `01 08 9d e3 02 ...`, which reads as a length above 2^60
(`unreplayable_wal` in `crates/graph/src/ladybug.rs`). A WAL written with
checksums off cannot be told apart this way (a 0.12–0.17 record stream can
read as a small length and a valid type), so next to such a header it is
refused as soon as it holds anything past its header; every engine cognee
runs writes checksums. An empty WAL, one without a complete record, and a
checksummed one in the 0.18+ format are not refused. The
`InitializationError` says the log "is not in the record format of lbug 0.18
and later" and that the engine "cannot replay a WAL in that format", names
the WAL and its size, and offers three ways out:

1. open and close the store once with the build that wrote it (lbug 0.14 for
   a cognee-rs store; the ladybug 0.15-0.17 that wrote it otherwise, 0.15/0.16
   for Python cognee v1.0.4-v1.4.x and 0.17 for a version-41 store): a clean close checkpoints the log into the store and deletes it,
   and the store then opens here;
2. delete `<graph>.wal` and `<graph>.wal.checkpoint` to accept losing those
   commits;
3. rebuild the graph: delete the store and every `<graph>.*` sidecar and run
   `cognify` again. `prune_system` with the graph does that for the shared
   store: it removes a refused store first (`remove_legacy_store`), and the
   engines then build on a fresh one.

A version-40 header next to a 0.18+ WAL is not refused, because the engine
replays it in full. Two writers leave one:

- this build, killed inside the upgrade checkpoint it runs at the open. The
  engine writes and syncs its WAL (one 58-byte `CHECKPOINT` record) and
  `<graph>.shadow` before it rewrites the main file, so a kill between the
  two (a few writes and two `fsync`s, on the first open only) leaves the
  version-40 header next to them. The next open completes the checkpoint: the
  300-node / 299-edge store killed there reopens with 300 / 299 at version
  54;
- lbug 0.18–0.23 (cognee-rs builds on lbug 0.23, Python cognee on ladybug
  0.23), which keep an older store's header until their first checkpoint: a
  0.15/0.16 store (Python cognee v1.0.4–v1.4.x) such a build opened, wrote
  to and was killed in before its first checkpoint. lbug 0.15.3 cannot replay
  that WAL (`Assertion failed ... wal_record.cpp line 76: UNREACHABLE_CODE`);
  the pinned engine replays it.

The fixtures `lbug-0.14.1-pending-wal.lbug` and `lbug-0.15.3-pending-wal.lbug`
(each with its `.wal`) and the test `the_linked_engine_drops_a_version_40_wal`
pin the engine's behaviour: when an engine replays such a WAL, that test
fails and the refusal can go. The sidecars an interrupted upgrade checkpoint
left (`lbug-0.14.1-clean.lbug.upgrade-killed.{wal,shadow}`, the same for
0.15.3) and the WAL ladybug 0.23.0 left next to the 0.15.3 store
(`lbug-0.15.3-clean.lbug.lbug-0.23.0.wal`) pin the other side:
`a_store_left_by_an_interrupted_upgrade_checkpoint_opens` and
`a_version_40_store_with_a_wal_lbug_0_23_wrote_opens_with_its_commits`.
Worth an upstream issue (a 0.12–0.17 WAL is retired silently); not filed from
here.

Earlier builds (O12) refused these stores before the engine opened them,
because lbug 0.23 read the `graphs` set unconditionally and, depending on the
stale bytes, failed (152 of 318 real 0.14 stores), opened with phantom catalog
entries, or allocated until the process was killed. That refusal is gone;
see the decisions below.

**Still read your graph again.** lbug 0.14.1 corrupted REL string properties
at `CHECKPOINT` (edges read back another edge's `relationship_name` and
`properties` once a store held about a thousand nodes). Opening the store does
not repair that: rebuild (re-`cognify`) any Ladybug store an earlier release
wrote, as before.

**Residual cases** (the header is a best effort for version 40,
[upstream's own note](https://github.com/LadybugDB/ladybug/pull/1742)): the
engine believes the format byte, so it reads a `graphs` set that is not there
when

1. a 0.14 store's uninitialised byte 44 happens to be 0x02 (none of 318 real
   0.14 stores measured; 4 carried other values), or
2. lbug 0.15 or 0.16 opened a 0.14 store and checkpointed it without a catalog
   change: that rewrites the header with the byte and keeps the old catalog
   (those releases had parsed the same bytes as a `graphs` set to open it, so
   only a store that happened to parse got that far).

Such a store with a stale tail usually fails cleanly while its catalog is
read, before anything is written, with one of two engine errors:
`Runtime exception: Corrupted data: read a length of … at offset …, but only
… bytes remain.` (the bounded deserializer) or `Runtime exception: Corrupted
catalog: unknown catalog entry type N.` (a tail that starts like a catalog
set). cognee reports either as an `InitializationError` that says "has
storage version 40 with the lbug 0.15+ header marker", names both cases, says
"the store was not modified", and gives the rebuild advice; match on that
text. Some such stores open instead, with phantom catalog entries that the
upgrade then keeps. How many depends on what the tail looks like; measured on
the clean fixture with byte 44 set to 0x02, under a 3 GiB cap:

| 1,500 tails each, unless noted | Failed | Opened with no graph | Opened with a phantom graph |
|---|---|---|---|
| uniformly random (two runs) | 1,497 and 1,500 (`Corrupted data`) | 2 and 0 | 1 and 0 |
| a plausible set prefix, random entry type | 1,497 (1,449 `Corrupted catalog`, 48 `Corrupted data`) | — | 3 |
| valid entry types | — | — | 97 |
| 600 well-formed `GRAPH` entries | 0 | — | 600 |

None crashed or ran out of memory. A residual store whose tail is zeros (a
clean 0.14 store that 0.16 checkpointed) opens normally.

**Other open errors**, explained by the header's storage version
(`LadybugAdapter::new`) only when the engine failed to read the catalog
(`Corrupted data:` or `Corrupted catalog:`):

- **40 without the format byte, 41–53**: an older Ladybug wrote it and the
  engine could not read its catalog; if cognee wrote it, delete it and run
  `cognify` again, linking here. (The engine reads these; a failure is not a
  known format issue, so no claim is made about the cause or the file.)
- **above 54**: a newer Ladybug wrote it; upgrade cognee or use a build that
  links a matching Ladybug. No delete advice. Said for any engine error but
  an `IO exception`.
- Every other engine error is reported as is, whatever the version: an `IO
  exception` (for example the file lock another process holds), a `Buffer
  manager exception` (a `graph.ladybug.max_db_size` below the engine's 8 MiB
  minimum), "The database may be checkpointing; please retry later" (a
  truncated store). None of them says anything about the format, and a
  healthy store must not be called broken over a configuration error.

**Decisions (F5):**

- **No refusal of the format before opening.** The engine reads exactly
  what lbug 0.14 wrote whenever the header says 0.14, which is the case the
  O12 refusal guarded against; refusing would only block stores that now
  open correctly. The one refusal left is the pending lbug 0.12–0.17 WAL
  above, which is about the WAL and not the catalog, and covers 0.15/0.16
  stores too. It looks at the WAL's format, not only the store's version, so
  a WAL the engine replays (its own, lbug 0.18+) is never refused.
- **`graph.ladybug.allow_unsafe_legacy_store` is a deprecated no-op** (env
  `GRAPH_LADYBUG_ALLOW_UNSAFE_LEGACY_STORE`; in Rust
  `LadybugOpenOptions::allow_unsafe_legacy_store`, `#[deprecated]`). There is
  nothing left to override, and the residual cases fail inside the engine,
  which no flag of cognee's can change. Nor does it open a store refused for
  its pending WAL: the ways out above lose nothing silently, and opening it
  anyway would. The key still loads, so a configuration or environment that
  sets it keeps working; `true` logs a warning, once per process (per-dataset
  storage opens one store per dataset). It goes in a later release.
- **`remove_legacy_store` and the prune reset stay, for the refused stores
  only** (`cognee_graph::remove_legacy_store`,
  `ComponentManager::remove_legacy_graph_store`, the reset in the bindings'
  `prune_system`). They exist because a refused store cannot be opened to be
  wiped. They now match a version-40 store next to an lbug 0.12–0.17 WAL (and the
  empty leftover of an interrupted removal); every other version-40 store
  opens, so `prune_system` with the graph wipes it through the engine,
  without deleting files behind it. The removal takes lbug's own `fcntl`
  lock first (a store another process holds is an error), never opens a
  descriptor on a store this process holds, refuses a symbolic link, and
  removes the WAL sidecars last, so a failed removal can be rerun. They never
  matched the residual cases (those open, or fail in the catalog), so a
  residual store still has to be deleted by hand, as before.

**Upgrade path:** none needed for the store format: run the new build and the
store is upgraded at its first checkpoint (one-way, see
[Storage version](#which-engine-gets-linked)). Close every process that has a
store open with the old build first, so no WAL is pending; a store left with
an lbug 0.12–0.17 one is refused (see *Pending lbug 0.12–0.17 WAL*). For the residual cases, and
for the 0.14.1 edge corruption above: delete the graph file and every
`<graph>.*` sidecar next to it (`.wal`, `.wal.checkpoint`, `.shadow`,
`.pinned.tmp`, `.tmp`, `.checkpoint.intent.lock`, `.checkpoint.apply.lock`;
see [Sidecar files](#sidecar-files)) and run `cognify` again on its datasets.

The path is resolved once before the open: lbug expands a leading `~` to the
home directory itself (`StorageUtils::expandPath`, home plus the rest of the
path verbatim), so the adapter expands it first, the same way
(`cognee_graph::resolve_store_path`, home from `dirs::home_dir`), and hands the
one resolved path to the store claim, the engine and the header read of the
open error.

#### Sidecar files

lbug 0.23 writes these sidecars next to a store at `<graph>` (lbug 0.23.0
`src/include/storage/storage_utils.h`), listed in
`cognee_graph::LADYBUG_SIDECAR_SUFFIXES`: `<graph>.wal` (the write-ahead
log), `<graph>.wal.checkpoint` (the WAL a checkpoint froze),
`<graph>.shadow` (pages a checkpoint stages), `<graph>.pinned.tmp` (the
pinned-checkpoint marker), `<graph>.tmp`, and the checkpoint lock files
`<graph>.checkpoint.intent.lock` / `<graph>.checkpoint.apply.lock`; the
pinned engine (SDK-1694 F5) has the same set. Delete them with the store,
whether by hand, by `remove_legacy_store`, or by the per-dataset handler's `delete_dataset`. Not in that list:
`<graph>.pk_validator.<N>.tmp`, the spill file of a primary-key check during
a `COPY` into a table without an index, which cognee never runs and lbug
never reads back at open; deleting `<graph>.*` by hand covers it too.

A stale one is not harmless (measured against lbug 0.23): it checks a `.wal` whose header it can
read against the store's database id, and refuses to open a store (a fresh
one at the same path included) next to a WAL another database wrote
("Database ID for temporary file '<graph>.wal' does not match the current
database"), until that file is deleted. A torn WAL with no readable header is
dropped; a `.shadow` with no WAL is deleted at the open (unless it is a 0.23
checkpoint bundle naming another database, which is refused too); the `.tmp`
and lock files do not survive an open and close.

Only the Ladybug
graph provider is affected; Postgres graphs are not.

The fixtures and tests are in `crates/graph/tests/ladybug_store_version.rs`.
When the engine is bumped, re-check them (an engine that reads the residual
stale-tail store makes `the_residual_0_14_case_is_a_clean_actionable_error`
fail on purpose, and one that replays a 0.12–0.17 WAL makes
`the_linked_engine_drops_a_version_40_wal` fail), `LBUG_STORAGE_VERSION` (tested against
`lbug::get_storage_version()`) and this section.
