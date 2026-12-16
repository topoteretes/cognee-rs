# Sharing one compile cache across worktrees (sccache)

Every fresh checkout starts with an empty `target/`, so it compiles the whole
dependency graph from scratch: about 4 minutes for
`cargo check --workspace --all-targets` and 8–9 for
`cargo test --workspace --no-run` on a 16-core machine. That cost is paid by
every Claude agent worktree (`.claude/worktrees/<name>`), by every fresh clone,
after `scripts/clean_all.sh`, and once more in `cognee-cloud-rs`, which compiles
the same dependencies again.

[sccache](https://github.com/mozilla/sccache) caches compiler outputs by a hash
of their inputs. Out of the box it barely helps here, because the absolute
checkout path is part of every key and each worktree has a different one. The
wrapper in [`scripts/sccache-wrapper/sccache`](../../scripts/sccache-wrapper/sccache)
fixes that with sccache's `SCCACHE_BASEDIRS`: it strips the target dir and the
checkout root from the keys, so all worktrees of both repos share one cache.

This is a local developer setup. CI does not use it (CI caches `target/` with
rust-cache and lbug's C++ with ccache).

## What it gains

Measured 2026-12-16 on a 16-core / 30 GB Linux machine, rustc 1.100.1, every
build in a brand-new worktree with an empty `target/`. "Warm" means the cache
was filled by an earlier build in a *different* worktree.

| Build (fresh worktree, empty `target/`) | Without sccache | With sccache, warm | Cache hit rate |
|---|---|---|---|
| cognee-rs `cargo check --workspace --all-targets` | 237 s | **80 s** | 99.2 % |
| cognee-rs `cargo clippy --workspace --all-targets` | — | **80 s** | 99.2 % |
| cognee-rs `cargo test --workspace --no-run` | ~510 s | **177 s** | 99.2 % |
| cognee-cloud-rs `cargo check --workspace --all-targets`, cache filled by cognee-cloud-rs | 268 s | **98 s** | 98.5 % |
| cognee-cloud-rs, same, cache filled **only by cognee-rs** | 268 s | 249 s | 59 % |
| two cognee-rs `check`s at once, `-j 8` each (one with `CARGO_TARGET_DIR` outside the checkout) | — | 140 s each | 99.2 % both |

- **Cold cache:** the first build with an empty cache costs ~4 % extra
  (248 s vs 237 s for the `check` above).
- **Edit loop:** touching a workspace crate and re-running the `check` takes
  3.6 s with the wrapper vs 3.5 s without; incremental compilation is
  unaffected.
- **Cross-repo:** cognee-cloud-rs reuses about 60 % of what cognee-rs compiled
  (all assembler, 86 % of C/C++, 45 % of Rust). The rest differs because cargo
  unifies features per workspace: cognee-rs's dev-dependencies turn on extra
  features of shared crates (e.g. tokio's `test-util`), and the changed hash
  propagates to everything built on top (arrow, datafusion, lance, the AWS SDK,
  …). After one cognee-cloud-rs build, its own worktrees hit 98.5 %.
- **Size:** one `main` revision of both repos — `check` and `test` profiles of
  cognee-rs plus `check` of cognee-cloud-rs — took 1.3 GiB.

What is never cached, and so sets the floor of a warm build:

- **workspace crates** — cargo builds them incrementally, and sccache does not
  cache incremental compiles. Editing a workspace crate is therefore exactly as
  fast as without sccache, and clippy's lint pass over the workspace crates
  always runs (its dependencies are plain `check` builds and do hit);
- **build scripts, proc-macros, binaries, cdylibs** — linked outputs are not
  cacheable; the build-script *runs* are not compiles at all;
- **linking** of test and example binaries, which dominates
  `cargo test --no-run` once the dependencies hit.

C/C++ and assembly compiled from build scripts through `cc-rs` (zstd, lz4,
sqlite, ring, …) are cached too, because the wrapper is named `sccache`.

## Setup

1. **Install sccache** (0.20 or newer; `SCCACHE_BASEDIRS` is recent). Either
   `cargo install sccache --locked`, or the release binary with its checksum
   verified:

   ```bash
   v=0.20.1; a=sccache-v$v-x86_64-unknown-linux-musl
   cd "$(mktemp -d)"
   curl -fsSLO https://github.com/mozilla/sccache/releases/download/v$v/$a.tar.gz
   curl -fsSLO https://github.com/mozilla/sccache/releases/download/v$v/$a.tar.gz.sha256
   echo "$(cat $a.tar.gz.sha256)  $a.tar.gz" | sha256sum -c -
   tar xzf $a.tar.gz && install -m755 $a/sccache "$HOME/.local/bin/sccache"
   ```

2. **Install the wrapper** — copy it, so it survives the worktree you copied it
   from. It must keep the file name `sccache`:

   ```bash
   install -D -m755 scripts/sccache-wrapper/sccache "$HOME/.local/lib/sccache-wt/sccache"
   ```

3. **Point cargo at it** for every project, in `~/.cargo/config.toml` (cargo
   does not expand `~` or `$HOME` here, so write the absolute path):

   ```toml
   [build]
   rustc-wrapper = "/home/<you>/.local/lib/sccache-wt/sccache"
   ```

No shell environment is needed: the wrapper defaults
`SCCACHE_DIR=$HOME/.cache/sccache` and `SCCACHE_CACHE_SIZE=20G`, and finds the
real binary in `~/.local/bin` or `~/.cargo/bin`. Export any of those (or
`SCCACHE_REAL=/path/to/sccache`) to override. One revision of both repos needs
~1.3 GiB (above), so 20 GiB keeps a dozen or so lockfile/toolchain generations
before LRU eviction starts; lower it on a small disk.

## Checking that it works

Each checkout (more exactly, each target dir and profile) gets its own sccache
server (see *How it works*), so ask the wrapper from inside the checkout, not
the bare `sccache`; it reports the server of the `debug` profile:

```bash
cd <checkout>
~/.local/lib/sccache-wt/sccache --show-stats   # hits/misses of this checkout's server
```

`Base directories` should list this checkout's `target/debug/`, `target/` and
root. A second worktree of an already-built revision should report a hit rate above 95 %.
To list every running server:
`ls "${XDG_RUNTIME_DIR:-/tmp}"/sccache-wt-*.sock`.

## Turning it off

- One command: `RUSTC_WRAPPER= cargo build` (an empty `RUSTC_WRAPPER`
  overrides `build.rustc-wrapper`).
- Everywhere: delete the `[build]` entry from `~/.cargo/config.toml`.

Switching the wrapper on or off does not invalidate an existing `target/`.

## Cache size and cleanup

`SCCACHE_CACHE_SIZE` is an LRU limit; sccache evicts the least recently used
entries itself. To start over: stop the servers, then delete the directory:

```bash
for s in "${XDG_RUNTIME_DIR:-/tmp}"/sccache-wt-*.sock; do
  [ -S "$s" ] && SCCACHE_SERVER_UDS=$s sccache --stop-server >/dev/null 2>&1
done
rm -rf ~/.cache/sccache
```

`scripts/clean_all.sh` never touches the sccache directory — that is the point:
the build after a clean is warm.

## How it works

For each compile the wrapper takes cargo's profile dir (`<target>/debug`, from
`OUT_DIR` or `--out-dir`) and runs sccache with
`SCCACHE_BASEDIRS=<profile dir>:<target dir>[:<checkout root>]` (the root only
when the target dir sits under a `target/` component). sccache strips the
longest matching base dir from paths before hashing, so
`<any>/target/debug/build/foo/<hash>/out` keys as `build/foo/<hash>/out` — the
same in every worktree, in `cognee-cloud-rs`, and with a target dir outside the
checkout (`CARGO_TARGET_DIR`, `--target-dir`).

Base dirs are a per-server setting, so each value gets its own sccache server,
on a socket named after a hash of it; all servers share `SCCACHE_DIR`. A server
exits after 10 idle minutes. Compiles without a target dir (cargo's rustc
probes) bypass sccache.

## Caveats

- **Several servers share one cache directory.** sccache documents its local
  cache as single-server. In practice the failure modes are soft: entries are
  written atomically (temp file + rename), a read of an entry another server
  evicted is a miss, and a write that loses a race is a counted write error, not
  a build error. Validated: two concurrent warm builds (table above) had no
  errors; two concurrent builds against a deliberately tiny 64 MiB cache, which
  forced constant eviction, both succeeded, with 1–2 read errors each counted
  as misses and the directory at 70 MiB. Two side effects: a server only sees
  entries that existed when it started, so two worktrees building *at the same
  time* do not share each other's new output; and each server enforces the size limit on its own view, so the
  directory can briefly exceed `SCCACHE_CACHE_SIZE` until the next server start
  trims it.
- **Hits need identical inputs.** A different `Cargo.lock` version, rustc,
  profile setting, feature set or `RUSTFLAGS` is a different key. Builds of an
  old branch against a cache filled by `main` hit less. `cognee-cloud-rs` shares
  entries with this repo only because it keeps shared package versions equal
  to `cognee-rust-oss/Cargo.lock` (`scripts/sync_lock_with_oss.py`) and mirrors
  these dev profiles; feature unification still differs (see *Cross-repo*
  above).
- **Baked-in paths can name another worktree.** A cached dependency keeps the
  paths it was compiled with, e.g. the `OUT_DIR` of an `include!`d generated
  file or an `env!("CARGO_MANIFEST_DIR")`, so worktree B may get an artifact
  whose embedded paths point into worktree A. Dependency sources live in
  `~/.cargo/registry` and are the same everywhere, and dependencies build
  without debug info, so this only shows up in such diagnostics paths.
- **Do not export `CARGO_INCREMENTAL=1`.** It makes every crate incremental,
  and sccache 0.20 then fails the build ("incremental compilation is
  prohibited"). Unset it, or turn the wrapper off for that command.
- **Not for CI.** CI runners are fresh machines; `Swatinem/rust-cache` and the
  ccache action already restore their caches.
