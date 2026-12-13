# Why lbug's C++ thirdparty keeps rebuilding (and the ccache setup that fixes it)

Investigated 2026-06-12 against `lbug` 0.14.1, which always compiled from
source. Since the move to 0.23.0 the default build links a pinned prebuilt
instead (see *Which engine gets linked* below), so this applies only to source
builds (Android, or `LBUG_BUILD_FROM_SOURCE`). The `lbug` crate (Ladybug graph DB) bundles the entire Ladybug C++ source tree and compiles it with CMake from its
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

From 0.17 on, the `lbug` crate's `build.rs` does not compile its bundled C++
by default: it runs `scripts/download_lbug.sh`, which fetches a prebuilt static
`liblbug` from the LadybugDB GitHub releases. With `LBUG_VERSION` unset it asks
for the **latest** release, so the crate version in `Cargo.toml` does not
decide which engine you link, and the result changes whenever upstream tags a
release. While triaging SDK-1128, tests that claimed 0.19.0 fixed a bug had in
fact linked the latest prebuilt, v0.21.2.

`.cargo/config.toml` therefore sets `LBUG_VERSION = "0.23.0"` (`force =
false`), matching `lbug = "=0.23.0"`. Keep the two in step.

**Why the prebuilt and not a source build (`LBUG_BUILD_FROM_SOURCE`).** Both
archives bundle zstd and lz4. Upstream's release archive is one combined
object with those symbols made local; a source build exports them
(`ZSTD_compressBound`, `LZ4_compress_default`, …), and any binary that also
links LanceDB's `zstd-sys` / `lz4-sys` fails to link on Linux with `rust-lld:
duplicate symbol`. The versions differ (Ladybug's zstd 1.5.7 vs `zstd-sys`'s
1.6.0), so `--allow-multiple-definition` would silently mix two zstd builds and
is not an option. lbug's `LBUG_LOCALIZE_BUNDLED_SYMBOLS` only post-processes a
*downloaded* archive. 0.14.1 had none of this because it compiled zstd inside a
C++ namespace (`lbug_zstd::`).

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
  explicitly. The release workflows run
  [`ci/lbug/prefetch-cross.sh`](../../ci/lbug/prefetch-cross.sh), which puts
  it at `$LBUG_PREBUILT_CACHE_DIR/version-<v>-<variant>/lib/`, where lbug's
  `build.rs` looks before downloading. `LBUG_LIBRARY_DIR` +
  `LBUG_INCLUDE_DIR` would also work, but `build.rs` then bakes
  `-Wl,-rpath,<build path>` into the shipped library.
- **No Android or iOS archives exist.** Those targets build from source
  (`LBUG_BUILD_FROM_SOURCE=1`, which `scripts/android-build-and-deploy.sh`
  sets). That is supported, but only safe in a binary that does not also link
  `zstd-sys`/`lz4-sys` (`android-default` drops LanceDB). The source build
  needs an OpenSSL 3 built for the target: point `OPENSSL_ROOT_DIR` at its
  prefix (the NDK ships none), and ship its `libssl.so`/`libcrypto.so` next to
  the binary.
- The macOS arm64 archive is built with `minos 13.3`.

The ccache setup above only matters for source builds now.

**Storage version.** The pin is exact because the engine version is also the
on-disk storage version. 0.23.0 writes storage code 53; it is the Ladybug the
Python SDK moves to in its next release, and the two SDKs can open each
other's stores only while they agree on it. Ladybug upgrades an older store's
header in place on its first checkpoint, after which older engines cannot open
it. Bump `lbug` together with Python cognee's `ladybug` pin (and its
`ladybug_version_mapping`), never alone.

Stores written by lbug 0.14 are a special case; see
[Stores written by lbug 0.14](#stores-written-by-lbug-014).

**Toolchain and runtime.** 0.23.0 needs a C++ standard library with
`<format>`: libstdc++ 13 (GCC 13+) on Linux. That holds for the prebuilt too,
because the crate's own C++ bridge includes `lbug.hpp`, which includes
`<format>`; GCC 11/12 hosts (Ubuntu 22.04, Amazon Linux 2023) cannot build the
`ladybug` feature. Unlike 0.14.1 the engine also links OpenSSL 3 (`libssl`,
`libcrypto`) dynamically, and `libatomic` on Linux. A source build additionally
needs OpenSSL 3 headers and a Python 3 interpreter.

## Stores written by lbug 0.14

(SDK-1694 O12.) lbug 0.23.0 accepts storage version 40, which lbug 0.12–0.16
all stamp, but it cannot read every store 0.14 wrote. From 0.15 on,
`Catalog::deserialize` reads one more catalog set, `graphs`, unconditionally
(lbug 0.23.0 `src/catalog/catalog.cpp:970`); 0.14's `Catalog::serialize` ends
at `internalFunctions` (lbug 0.14.1 `src/catalog/catalog.cpp:594-604`). 0.23
therefore parses the bytes after the 0.14 catalog as a `graphs` set. 0.14 does
not zero the rest of the catalog page:

- **Zeros there** (a store written by a fresh process): the set reads as
  empty, the store opens, and its header is rewritten to storage version 53 at
  the first checkpoint. (cognee refuses it up front all the same, below; the
  override opens it.)
- **Stale bytes there** (a store written by a process that had used that
  memory before): the open fails while the catalog is read, before anything is
  written, and the store is left as it was. The engine error is typically
  `std::bad_alloc` or `basic_string::_M_replace_aux`, also "Reading past the
  end of the file" or an internal assertion (`UNREACHABLE_CODE`). Of 318 real
  0.14 stores left by earlier C API smoke runs, 166 opened and 152 failed this
  way. The engine message varies, so match on the adapter's text instead:
  "has storage version 40".
- **Rarer outcomes with stale bytes**: the bytes can also parse as a valid set,
  and the store then opens silently with phantom catalog entries that persist
  after the upgrade; or a length read from them makes the engine allocate
  without bound until the process is killed for running out of memory (10 of
  3,000 fuzzed tails between them).

Which of these a store gets cannot be told without letting the engine read
it, so **a store lbug 0.12–0.14 wrote is refused before opening**.
`LadybugAdapter::with_options` reads the header after claiming the path and,
for storage version 40 *without* the header-format byte lbug 0.15+ writes,
returns an `InitializationError` without the engine ever touching the file
("has storage version 40 without the lbug 0.15+ header marker … refused before
opening; the store was not modified", plus the rebuild advice and the
override).

The marker: lbug 0.15+ `DatabaseHeader::serialize` writes a header-format byte,
`HEADER_FORMAT_VERSION_WITH_DATAFILE_NUM_PAGES = 2`, right after the database
id, at offset 44 (magic 4, storage version 8, catalog and metadata page ranges
4 + 4 each, database id 16), and `DatabaseHeader::deserialize` reads it back
(lbug 0.23.0 `src/storage/database_header.cpp`). lbug 0.14.1's
`DatabaseHeader::serialize` ends at the database id ("Old format (e.g.
lbug-0.14.1) ends here", the 0.23 reader notes), so a 0.14 store has whatever
the page held there, usually 0. Stores written by the `ladybug` 0.15.3 wheel
carry 0x02 (`cognee_graph::read_store_header_format`,
`cognee_graph::is_lbug_014_store`). A version-40 file too short to reach byte
44 counts as having no marker.

Version-40 stores lbug 0.15 and 0.16 wrote carry the marker and the `graphs`
set and **open normally**: among them Python cognee v1.0.4–v1.4.x, which pinned
ladybug 0.16 (`ladybug==0.16.0` from 2026-05-02, then `>=0.16.0,<0.18`).
Current Python cognee (ladybug floor 0.17 since 2026-08-14) writes version 41
and up.

**Residual risk:** 0.14 leaves byte 44 uninitialised, so a 0.14 store can
carry 0x02 there by chance. Of 318 real 0.14 stores measured, none did (314
had 0, 4 other values). Such a store goes to the engine like any other; if the
open fails, the post-open error below gives the rebuild advice; the rarer
silent-open and memory outcomes are not excluded for it.

The path is resolved once before any of this: lbug expands a leading `~` to the
home directory itself (`StorageUtils::expandPath`, home plus the rest of the
path verbatim), so the adapter expands it first, the same way
(`cognee_graph::resolve_store_path`, home from `dirs::home_dir`), and hands the
one resolved path to the store claim, the header check and the engine.

**Override, for edge cases** (a 0.14 store known to be safe, for example one
whose writer was a fresh process):
`graph.ladybug.allow_unsafe_legacy_store = true` (env
`GRAPH_LADYBUG_ALLOW_UNSAFE_LEGACY_STORE`; in Rust
`LadybugOpenOptions { allow_unsafe_legacy_store: true, .. }`). The engine then
opens the store and upgrades it in place, or fails as described above, and
for a stale-tail 0.14 store it may also open with corrupted catalog entries or
exhaust memory. Use it once, to upgrade a known-good store, and turn it off
again: after a clean close an upgraded store has version 53 and needs no
override. An override open that dies before its first checkpoint keeps the old
header, with 0.23 WAL records, and is refused again.

lbug 0.15.3 fails on the same stores, so this is not a 0.23 regression, and
the adapter cannot repair a store without parsing the 0.14 catalog. When the
engine refuses a store it did open (one not refused up front, or a 0.14 store
with the override), `LadybugAdapter::new` explains it by the header's storage
version:

- **40**: the store was written by lbug 0.12–0.16 (cognee-rs
  wrote it with 0.14), the engine failed reading its catalog so the store was
  not modified, and delete it and run `cognify` again, linking here.
- **41–52**: an older Ladybug wrote it; if cognee did, rebuild it the same way.
- **above 53**: a newer Ladybug wrote it; upgrade cognee or use a build that
  links a matching Ladybug. No delete advice.
- An engine `IO exception` (for example the file lock another process holds)
  is reported as is, whatever the version.

**Upgrade path:** there is no in-place migration and no export from 0.14 here.
Delete each Ladybug store cognee-rs wrote before the 0.23 upgrade (the graph
file and every `<graph>.*` sidecar next to it: `.wal`, `.wal.checkpoint`,
`.shadow`, `.pinned.tmp`, `.tmp`, `.checkpoint.intent.lock`,
`.checkpoint.apply.lock`; see [Sidecar files](#sidecar-files)) and run
`cognify` again on its datasets, which the
REL-property corruption of 0.14.1 already requires. Or let **`prune_system`
with the graph** do the deletion. An lbug 0.12–0.14 store is refused before
opening, so it cannot be opened to be wiped; the bindings' `prune_system`
(`pruneGraph`, on by default) therefore first removes the shared store and its
sidecars without opening it, when it is an lbug 0.12–0.14 store no process has open (with or
without the override), and the next warm creates a fresh store
(`ComponentManager::remove_legacy_graph_store`, built on
`cognee_graph::remove_legacy_store`). That is the recovery path for an embedded
or mobile app, which cannot reach a file in app-private storage. It runs only
for a prune call that passes the handle's checks (not closed, strict config
valid), so an invalid call deletes nothing, and not under per-dataset storage
(`ENABLE_BACKEND_ACCESS_CONTROL`), whose prune never touches the shared store.

How it stays safe: it claims the path in this process first and leaves a store
this process has open entirely alone, without opening a descriptor on it (POSIX
drops every `fcntl` lock a process holds on a file when the process closes
*any* descriptor to it, lbug's lock included, which would let a second process
open the store); it then takes lbug's own lock (a non-blocking whole-file
`F_WRLCK` via `fcntl(F_SETLK)`), so a store another process has open fails
with "in use by another process" and nothing is deleted; and it reads the
header and removes the files while holding that lock.

Limitations:

- Only the shared store (`graph.file_path` or `<system root>/graph`), only the
  `ladybug` / `kuzu` providers, and not under `ENABLE_BACKEND_ACCESS_CONTROL`:
  neither per-dataset stores nor the shared store are touched in that mode. A Rust caller of
  `cognee::prune_system` that builds its own engines calls
  `cognee_graph::remove_legacy_store` itself, before opening the store.
- A 0.14 store whose uninitialised byte 44 happens to be 0x02 is not matched
  (the residual risk above), so prune cannot reset it; delete it by hand.
- A store path that is a symbolic link is refused with an error (removing the
  link would leave the target and its `.wal`); delete the target by hand.
- A store another process has open fails the prune with "in use by another
  process"; close it there first.
- A store the process cannot open read-write (for example mode 0444) is left
  in place without an error; delete it by hand.
- The removal is not atomic, but it can be retried: under the lock, every
  sidecar goes first ([Sidecar files](#sidecar-files)), then the store is
  truncated to 0 bytes (so a process that opened it before the unlink and
  locks it afterwards finds an empty store), then the store goes. When a
  sidecar cannot be removed (permissions, `EBUSY`, a directory in its place),
  the call fails with the store still whole; fix the cause and run it again.
  An empty store with sidecars still next to it, which earlier, unreleased builds
  (that truncated first) left after such a failure, is removed as well, under the
  same claim, lock and symlink rules. A process that opened the file before
  the truncation and reads through its own descriptor afterwards is an
  accepted residual.
- The in-process guard is keyed by the canonical path: it does not see a hard
  link to the same file, a second copy of cognee's statics in one process, or
  lbug used directly by other code in the process.
- POSIX only; on other platforms it removes nothing, so delete the store by
  hand.

#### Sidecar files

lbug 0.23 writes these sidecars next to a store at `<graph>` (lbug 0.23.0
`src/include/storage/storage_utils.h`), listed in
`cognee_graph::LADYBUG_SIDECAR_SUFFIXES`: `<graph>.wal` (the write-ahead
log), `<graph>.wal.checkpoint` (the WAL a checkpoint froze),
`<graph>.shadow` (pages a checkpoint stages), `<graph>.pinned.tmp` (the
pinned-checkpoint marker), `<graph>.tmp`, and the checkpoint lock files
`<graph>.checkpoint.intent.lock` / `<graph>.checkpoint.apply.lock`. Delete
them with the store, whether by hand, by `remove_legacy_store`, or by the
per-dataset handler's `delete_dataset`. Not in that list:
`<graph>.pk_validator.<N>.tmp`, the spill file of a primary-key check during
a `COPY` into a table without an index, which cognee never runs and lbug
never reads back at open; deleting `<graph>.*` by hand covers it too.

A stale one is not harmless: lbug 0.23 checks a `.wal` whose header it can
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
When `lbug` is bumped, re-check them (a fixed engine makes the stale-tail test
fail on purpose), `LBUG_STORAGE_VERSION` (tested against
`lbug::get_storage_version()`) and this section.
